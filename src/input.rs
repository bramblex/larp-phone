use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows_sys::Win32::Media::Multimedia::{JOYCAPSW, JOYINFOEX, joyGetDevCapsW, joyGetPosEx};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_BACK, VK_CONTROL, VK_DOWN, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_UP,
};
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT,
    XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XInputGetState,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use crate::protocol::LogicalKey;

const JOY_RETURNBUTTONS: u32 = 0x0000_0080;
const JOY_RETURNPOV: u32 = 0x0000_0040;
const JOY_RETURNFLAGS: u32 = JOY_RETURNBUTTONS | JOY_RETURNPOV;
const FLYDIGI_VIDS: [u16; 2] = [0x04B4, 0x37D7];

const BIT_UP: u32 = 1 << 0;
const BIT_DOWN: u32 = 1 << 1;
const BIT_LEFT: u32 = 1 << 2;
const BIT_RIGHT: u32 = 1 << 3;
const BIT_CONFIRM: u32 = 1 << 4;
const BIT_BACK: u32 = 1 << 5;
const BIT_FN1: u32 = 1 << 6;
const BIT_FN2: u32 = 1 << 7;
const BIT_LB: u32 = 1 << 8;
const BIT_RB: u32 = 1 << 9;

pub const HOLD_BACK_THRESHOLD: Duration = Duration::from_millis(550);
const HOLD_BACK_SHOW_DELAY: Duration = Duration::from_millis(160);
const REPEAT_INITIAL: Duration = Duration::from_millis(360);
const REPEAT_INTERVAL: Duration = Duration::from_millis(130);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPhase {
    Press,
    Repeat,
    Release,
}

impl KeyPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyPhase::Press => "press",
            KeyPhase::Repeat => "repeat",
            KeyPhase::Release => "release",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputAction {
    EnterHub,
    ExitToNative,
    ForceExitApp,
    Key { key: LogicalKey, phase: KeyPhase },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputMode {
    Closed,
    Native,
    HubHome,
    AppActive,
}

pub struct InputPoller {
    prev_mask: u32,
    repeat_due: HashMap<u32, Instant>,
    hold_down_since: Option<Instant>,
    hold_triggered: bool,
    disable_hold_exit: bool,
    dinput_profiles: Vec<(u32, bool)>,
    last_caps_scan: Instant,
    always_allow_keyboard: bool,
    game_pid: Option<u32>,
}

impl InputPoller {
    pub fn new(always_allow_keyboard: bool, game_pid: Option<u32>) -> Self {
        Self {
            prev_mask: 0,
            repeat_due: HashMap::new(),
            hold_down_since: None,
            hold_triggered: false,
            disable_hold_exit: false,
            dinput_profiles: Vec::new(),
            last_caps_scan: Instant::now() - Duration::from_secs(10),
            always_allow_keyboard,
            game_pid,
        }
    }

    #[allow(dead_code)]
    pub fn set_game_pid(&mut self, pid: Option<u32>) {
        self.game_pid = pid;
    }

    /// When `true` (action games / emulators), `B / Backspace` is forwarded immediately with
    /// press & release phases, and the unconditional force-exit escape hatch moves to `Hold RB / E`.
    pub fn set_disable_hold_exit(&mut self, disable: bool) {
        if self.disable_hold_exit != disable {
            self.disable_hold_exit = disable;
            self.reset_hold();
        }
    }

    pub fn hold_exit_uses_rb(&self) -> bool {
        self.disable_hold_exit
    }

    /// Returns progress in `0.0..=1.0` if user is holding the force-exit key inside an active plugin.
    pub fn hold_back_progress(&self, now: Instant) -> Option<f32> {
        let since = self.hold_down_since?;
        if self.hold_triggered {
            return None;
        }
        let elapsed = now.saturating_duration_since(since);
        if elapsed < HOLD_BACK_SHOW_DELAY {
            return None;
        }
        let span = HOLD_BACK_THRESHOLD.saturating_sub(HOLD_BACK_SHOW_DELAY).as_secs_f32();
        let prog = elapsed.saturating_sub(HOLD_BACK_SHOW_DELAY).as_secs_f32() / span.max(0.05);
        Some(prog.clamp(0.0, 1.0))
    }

    pub fn reset_hold(&mut self) {
        self.hold_down_since = None;
        self.hold_triggered = false;
        self.repeat_due.clear();
    }

    pub fn poll(&mut self, mode: InputMode, now: Instant) -> Vec<InputAction> {
        if mode == InputMode::Closed {
            self.prev_mask = 0;
            self.reset_hold();
            return Vec::new();
        }
        let mask = self.sample_hardware(now);
        self.process_mask(mode, mask, now)
    }

    fn process_mask(&mut self, mode: InputMode, mask: u32, now: Instant) -> Vec<InputAction> {
        let mut actions = Vec::new();
        let prev = self.prev_mask;
        self.prev_mask = mask;

        match mode {
            InputMode::Closed => {
                self.reset_hold();
            }
            InputMode::Native => {
                self.reset_hold();
                let rb_rising = (mask & BIT_RB) != 0 && (prev & BIT_RB) == 0;
                let lb_held = (mask & BIT_LB) != 0;
                if rb_rising && !lb_held {
                    actions.push(InputAction::EnterHub);
                }
            }
            InputMode::HubHome | InputMode::AppActive => {
                // System key: LB / Q immediately exits Phone Hub back to native game phone
                if (mask & BIT_LB) != 0 && (prev & BIT_LB) == 0 {
                    self.reset_hold();
                    actions.push(InputAction::ExitToNative);
                    return actions;
                }

                // Force-exit & Back handling:
                // - In AppActive with `disable_hold_exit == false`:
                //     Hold B / Backspace >= 550ms -> ForceExitApp; short press -> LogicalKey::Back on release.
                // - In AppActive with `disable_hold_exit == true` (game / emulator mode):
                //     Hold RB / E >= 550ms -> ForceExitApp; B / Backspace forwards immediately (Press + Release).
                // - In HubHome: instant press -> LogicalKey::Back.
                let b_now = (mask & BIT_BACK) != 0;
                let b_prev = (prev & BIT_BACK) != 0;
                let rb_now = (mask & BIT_RB) != 0;
                let rb_prev = (prev & BIT_RB) != 0;

                if mode == InputMode::AppActive {
                    if self.disable_hold_exit {
                        if rb_now && !rb_prev {
                            self.hold_down_since = Some(now);
                            self.hold_triggered = false;
                        } else if rb_now {
                            if let Some(since) = self.hold_down_since {
                                if !self.hold_triggered && now.saturating_duration_since(since) >= HOLD_BACK_THRESHOLD {
                                    self.hold_triggered = true;
                                    self.hold_down_since = None;
                                    self.repeat_due.clear();
                                    actions.push(InputAction::ForceExitApp);
                                    return actions;
                                }
                            }
                        } else if !rb_now && rb_prev {
                            self.hold_down_since = None;
                            self.hold_triggered = false;
                        }

                        if b_now && !b_prev {
                            actions.push(InputAction::Key {
                                key: LogicalKey::Back,
                                phase: KeyPhase::Press,
                            });
                        } else if !b_now && b_prev {
                            actions.push(InputAction::Key {
                                key: LogicalKey::Back,
                                phase: KeyPhase::Release,
                            });
                        }
                    } else if b_now && !b_prev {
                        self.hold_down_since = Some(now);
                        self.hold_triggered = false;
                    } else if b_now {
                        if let Some(since) = self.hold_down_since {
                            if !self.hold_triggered && now.saturating_duration_since(since) >= HOLD_BACK_THRESHOLD {
                                self.hold_triggered = true;
                                self.hold_down_since = None;
                                self.repeat_due.clear();
                                actions.push(InputAction::ForceExitApp);
                                return actions;
                            }
                        }
                    } else if !b_now && b_prev {
                        let was_triggered = self.hold_triggered;
                        let had_down = self.hold_down_since.take().is_some();
                        self.hold_triggered = false;
                        if had_down && !was_triggered {
                            actions.push(InputAction::Key {
                                key: LogicalKey::Back,
                                phase: KeyPhase::Press,
                            });
                        }
                    }
                } else {
                    self.hold_down_since = None;
                    self.hold_triggered = false;
                    if b_now && !b_prev {
                        actions.push(InputAction::Key {
                            key: LogicalKey::Back,
                            phase: KeyPhase::Press,
                        });
                    }
                }

                // Other 7 logical keys (RB is never forwarded to apps)
                const BINDINGS: [(u32, LogicalKey, bool); 7] = [
                    (BIT_UP, LogicalKey::Up, true),
                    (BIT_DOWN, LogicalKey::Down, true),
                    (BIT_LEFT, LogicalKey::Left, true),
                    (BIT_RIGHT, LogicalKey::Right, true),
                    (BIT_CONFIRM, LogicalKey::Confirm, false),
                    (BIT_FN1, LogicalKey::Fn1, false),
                    (BIT_FN2, LogicalKey::Fn2, false),
                ];

                for (bit, key, repeatable) in BINDINGS {
                    let pressed = (mask & bit) != 0;
                    let was = (prev & bit) != 0;
                    if pressed && !was {
                        actions.push(InputAction::Key {
                            key,
                            phase: KeyPhase::Press,
                        });
                        if repeatable {
                            self.repeat_due.insert(bit, now + REPEAT_INITIAL);
                        }
                    } else if pressed && repeatable {
                        if let Some(due) = self.repeat_due.get(&bit).copied() {
                            if now >= due {
                                actions.push(InputAction::Key {
                                    key,
                                    phase: KeyPhase::Repeat,
                                });
                                self.repeat_due.insert(bit, now + REPEAT_INTERVAL);
                            }
                        }
                    } else if !pressed && was {
                        self.repeat_due.remove(&bit);
                        actions.push(InputAction::Key {
                            key,
                            phase: KeyPhase::Release,
                        });
                    } else {
                        self.repeat_due.remove(&bit);
                    }
                }
            }
        }

        actions
    }

    fn sample_hardware(&mut self, now: Instant) -> u32 {
        let mut mask = 0u32;

        // 1. XInput pads (slots 0..4)
        let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
        for slot in 0..4u32 {
            let res = unsafe { XInputGetState(slot, &mut state) };
            if res == 0 {
                let b = state.Gamepad.wButtons;
                if (b & XINPUT_GAMEPAD_DPAD_UP as u16) != 0 { mask |= BIT_UP; }
                if (b & XINPUT_GAMEPAD_DPAD_DOWN as u16) != 0 { mask |= BIT_DOWN; }
                if (b & XINPUT_GAMEPAD_DPAD_LEFT as u16) != 0 { mask |= BIT_LEFT; }
                if (b & XINPUT_GAMEPAD_DPAD_RIGHT as u16) != 0 { mask |= BIT_RIGHT; }
                if (b & XINPUT_GAMEPAD_A as u16) != 0 { mask |= BIT_CONFIRM; }
                if (b & XINPUT_GAMEPAD_B as u16) != 0 { mask |= BIT_BACK; }
                if (b & XINPUT_GAMEPAD_X as u16) != 0 { mask |= BIT_FN1; }
                if (b & XINPUT_GAMEPAD_Y as u16) != 0 { mask |= BIT_FN2; }
                if (b & XINPUT_GAMEPAD_LEFT_SHOULDER as u16) != 0 { mask |= BIT_LB; }
                if (b & XINPUT_GAMEPAD_RIGHT_SHOULDER as u16) != 0 { mask |= BIT_RB; }
            }
        }

        // 2. WinMM DInput pads (e.g. Flydigi DInput mode)
        if now.saturating_duration_since(self.last_caps_scan) >= Duration::from_secs(3) {
            self.last_caps_scan = now;
            self.dinput_profiles.clear();
            let mut caps: JOYCAPSW = unsafe { std::mem::zeroed() };
            let caps_sz = std::mem::size_of::<JOYCAPSW>() as u32;
            for jid in 0..8u32 {
                if unsafe { joyGetDevCapsW(jid as usize, &mut caps, caps_sz) } == 0 && caps.wNumButtons > 0 {
                    let w_mid = caps.wMid;
                    let is_flydigi = FLYDIGI_VIDS.contains(&w_mid) || caps.wNumButtons >= 15;
                    self.dinput_profiles.push((jid, is_flydigi));
                }
            }
        }
        let mut joy: JOYINFOEX = unsafe { std::mem::zeroed() };
        joy.dwSize = std::mem::size_of::<JOYINFOEX>() as u32;
        joy.dwFlags = JOY_RETURNFLAGS;
        for &(jid, is_flydigi) in &self.dinput_profiles {
            if unsafe { joyGetPosEx(jid, &mut joy) } == 0 {
                mask |= decode_pov(joy.dwPOV);
                let raw = joy.dwButtons;
                if is_flydigi {
                    if (raw & 0x0001) != 0 { mask |= BIT_CONFIRM; }
                    if (raw & 0x0002) != 0 { mask |= BIT_BACK; }
                    if (raw & 0x0008) != 0 { mask |= BIT_FN1; }
                    if (raw & 0x0010) != 0 { mask |= BIT_FN2; }
                    if (raw & 0x0040) != 0 { mask |= BIT_LB; }
                    if (raw & 0x0080) != 0 { mask |= BIT_RB; }
                } else {
                    if (raw & 0x0001) != 0 { mask |= BIT_CONFIRM; }
                    if (raw & 0x0002) != 0 { mask |= BIT_BACK; }
                    if (raw & 0x0004) != 0 { mask |= BIT_FN1; }
                    if (raw & 0x0008) != 0 { mask |= BIT_FN2; }
                    if (raw & 0x0010) != 0 { mask |= BIT_LB; }
                    if (raw & 0x0020) != 0 { mask |= BIT_RB; }
                }
            }
        }

        // 3. Keyboard 10 bare keys (no Alt required, only when GTA6/larp window is foreground or always-open mode)
        if self.should_read_keyboard() {
            let mod_held = key_down(VK_MENU as i32) || key_down(VK_CONTROL as i32);
            if !mod_held {
                if key_down(VK_UP as i32) { mask |= BIT_UP; }
                if key_down(VK_DOWN as i32) { mask |= BIT_DOWN; }
                if key_down(VK_LEFT as i32) { mask |= BIT_LEFT; }
                if key_down(VK_RIGHT as i32) { mask |= BIT_RIGHT; }
                if key_down(VK_RETURN as i32) { mask |= BIT_CONFIRM; }
                if key_down(VK_BACK as i32) { mask |= BIT_BACK; }
                if key_down(b'X' as i32) { mask |= BIT_FN1; }
                if key_down(b'Y' as i32) { mask |= BIT_FN2; }
                if key_down(b'Q' as i32) { mask |= BIT_LB; }
                if key_down(b'E' as i32) { mask |= BIT_RB; }
            }
        }

        mask
    }

    fn should_read_keyboard(&self) -> bool {
        if self.always_allow_keyboard {
            return true;
        }
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() {
            return false;
        }
        let mut fg_pid = 0u32;
        unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) };
        if let Some(target_pid) = self.game_pid {
            return fg_pid == target_pid;
        }
        // Fallback: allow if foreground window belongs to a `larp.exe` process
        is_pid_larp(fg_pid)
    }
}

fn key_down(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

fn decode_pov(pov: u32) -> u32 {
    if pov >= 65535 {
        return 0;
    }
    let mut out = 0u32;
    if matches!(pov, 0 | 4500 | 31500) { out |= BIT_UP; }
    if matches!(pov, 13500 | 18000 | 22500) { out |= BIT_DOWN; }
    if matches!(pov, 22500 | 27000 | 31500) { out |= BIT_LEFT; }
    if matches!(pov, 4500 | 9000 | 13500) { out |= BIT_RIGHT; }
    out
}

fn is_pid_larp(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    if pid == 0 {
        return false;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return false;
    }
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(h) };
    if ok == 0 || len == 0 {
        return false;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
    path.ends_with("\\larp.exe") || path.ends_with("/larp.exe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_b_force_exits_without_sending_short_back() {
        let mut poller = InputPoller::new(true, None);
        let t0 = Instant::now();

        // Press B in AppActive -> should NOT emit Back immediately
        let a1 = poller.process_mask(InputMode::AppActive, BIT_BACK, t0);
        assert!(a1.is_empty());

        // Still held at 300ms -> progress > 0, no event yet
        let a2 = poller.process_mask(InputMode::AppActive, BIT_BACK, t0 + Duration::from_millis(300));
        assert!(a2.is_empty());
        assert!(poller.hold_back_progress(t0 + Duration::from_millis(300)).is_some());

        // Held >= 550ms -> ForceExitApp
        let a3 = poller.process_mask(InputMode::AppActive, BIT_BACK, t0 + Duration::from_millis(560));
        assert_eq!(a3, vec![InputAction::ForceExitApp]);

        // Releasing B after ForceExitApp -> must NOT emit Back
        let a4 = poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(620));
        assert!(a4.is_empty());
    }

    #[test]
    fn short_b_emits_back_on_release_and_rb_never_forwards_to_app() {
        let mut poller = InputPoller::new(true, None);
        let t0 = Instant::now();

        // Short press B in AppActive
        assert!(poller.process_mask(InputMode::AppActive, BIT_BACK, t0).is_empty());
        let rel = poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(120));
        assert_eq!(
            rel,
            vec![InputAction::Key {
                key: LogicalKey::Back,
                phase: KeyPhase::Press,
            }]
        );

        // RB in AppActive must NOT be forwarded
        let rb = poller.process_mask(InputMode::AppActive, BIT_RB, t0 + Duration::from_millis(200));
        assert!(rb.is_empty());
    }

    #[test]
    fn disable_hold_exit_forwards_b_immediately_with_release_and_uses_hold_rb() {
        let mut poller = InputPoller::new(true, None);
        poller.set_disable_hold_exit(true);
        let t0 = Instant::now();

        // Press B immediately emits Press; holding B does NOT force-exit
        let p = poller.process_mask(InputMode::AppActive, BIT_BACK, t0);
        assert_eq!(
            p,
            vec![InputAction::Key {
                key: LogicalKey::Back,
                phase: KeyPhase::Press,
            }]
        );
        let held = poller.process_mask(InputMode::AppActive, BIT_BACK, t0 + Duration::from_millis(700));
        assert!(held.is_empty());
        let rel = poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(750));
        assert_eq!(
            rel,
            vec![InputAction::Key {
                key: LogicalKey::Back,
                phase: KeyPhase::Release,
            }]
        );

        // Hold RB >= 550ms force exits
        assert!(poller.process_mask(InputMode::AppActive, BIT_RB, t0 + Duration::from_millis(800)).is_empty());
        let exit = poller.process_mask(InputMode::AppActive, BIT_RB, t0 + Duration::from_millis(1400));
        assert_eq!(exit, vec![InputAction::ForceExitApp]);
    }
}
