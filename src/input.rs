use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_BACK, VK_CONTROL, VK_DOWN, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_UP,
};
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT,
    XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
    XINPUT_STATE, XInputGetState,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use larp_phone_protocol::LogicalKey;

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
const BIT_R3: u32 = 1 << 10;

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
            always_allow_keyboard,
            game_pid,
        }
    }

    #[allow(dead_code)]
    pub fn set_game_pid(&mut self, pid: Option<u32>) {
        self.game_pid = pid;
    }

    /// When `true` (action games / emulators like GBA), `B / Backspace`, `LB / Q`, and `RB / E`
    /// are all forwarded immediately with press & release phases, while `R3 / H` handles both
    /// short-press ExitToNative and hold (>= 550ms) ForceExitApp.
    pub fn set_disable_hold_exit(&mut self, disable: bool) {
        if self.disable_hold_exit != disable {
            self.disable_hold_exit = disable;
            self.reset_hold();
        }
    }

    pub fn hold_exit_uses_r3(&self) -> bool {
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
        let mask = self.sample_hardware();
        self.process_mask(mode, mask, now)
    }

    fn process_mask(&mut self, mode: InputMode, mask: u32, now: Instant) -> Vec<InputAction> {
        let mut actions = Vec::new();
        let prev = self.prev_mask;
        self.prev_mask = mask;

        let r3_now = (mask & BIT_R3) != 0;
        let r3_prev = (prev & BIT_R3) != 0;

        match mode {
            InputMode::Closed => {
                self.reset_hold();
            }
            InputMode::Native => {
                self.reset_hold();
                if r3_now && !r3_prev {
                    actions.push(InputAction::EnterHub);
                }
            }
            InputMode::HubHome | InputMode::AppActive => {
                // System toggle key R3 / H:
                // - In HubHome or normal AppActive (`disable_hold_exit == false`):
                //     Rising edge immediately exits Phone Hub back to native phone.
                // - In game/emulator AppActive (`disable_hold_exit == true`):
                //     Hold R3 / H >= 550ms -> ForceExitApp back to Phone Hub desktop;
                //     Short press R3 / H (release < 550ms) -> ExitToNative.
                if mode == InputMode::AppActive && self.disable_hold_exit {
                    if r3_now && !r3_prev {
                        self.hold_down_since = Some(now);
                        self.hold_triggered = false;
                    } else if r3_now {
                        if let Some(since) = self.hold_down_since {
                            if !self.hold_triggered && now.saturating_duration_since(since) >= HOLD_BACK_THRESHOLD {
                                self.hold_triggered = true;
                                self.hold_down_since = None;
                                self.repeat_due.clear();
                                actions.push(InputAction::ForceExitApp);
                                return actions;
                            }
                        }
                    } else if !r3_now && r3_prev {
                        let was_triggered = self.hold_triggered;
                        let had_down = self.hold_down_since.take().is_some();
                        self.hold_triggered = false;
                        if had_down && !was_triggered {
                            self.reset_hold();
                            actions.push(InputAction::ExitToNative);
                            return actions;
                        }
                    }
                } else if r3_now && !r3_prev {
                    self.reset_hold();
                    actions.push(InputAction::ExitToNative);
                    return actions;
                }

                // Back (B / Backspace) handling:
                // - In AppActive with `disable_hold_exit == true`: immediate Press + Release.
                // - In AppActive with `disable_hold_exit == false`: hold >= 550ms -> ForceExitApp;
                //   short press -> LogicalKey::Back on release.
                // - In HubHome: instant Press -> LogicalKey::Back (dismiss phone while keeping sticky Hub pref).
                let b_now = (mask & BIT_BACK) != 0;
                let b_prev = (prev & BIT_BACK) != 0;

                if mode == InputMode::AppActive {
                    if self.disable_hold_exit {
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

                // Other 9 logical keys (D-Pad, A, X, Y, LB, RB — all hijacked for Hub/Apps)
                const BINDINGS: [(u32, LogicalKey, bool); 9] = [
                    (BIT_UP, LogicalKey::Up, true),
                    (BIT_DOWN, LogicalKey::Down, true),
                    (BIT_LEFT, LogicalKey::Left, true),
                    (BIT_RIGHT, LogicalKey::Right, true),
                    (BIT_CONFIRM, LogicalKey::Confirm, false),
                    (BIT_FN1, LogicalKey::Fn1, false),
                    (BIT_FN2, LogicalKey::Fn2, false),
                    (BIT_LB, LogicalKey::Lb, false),
                    (BIT_RB, LogicalKey::Rb, false),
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

    fn sample_hardware(&mut self) -> u32 {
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
                if (b & XINPUT_GAMEPAD_RIGHT_THUMB as u16) != 0 { mask |= BIT_R3; }
            }
        }

        // 2. Keyboard 11 bare keys (only when GTA6/larp window is foreground or always-open mode)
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
                if key_down(b'H' as i32) { mask |= BIT_R3; }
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
    fn r3_toggles_enter_and_exit_hub_without_retriggering_while_held() {
        let mut poller = InputPoller::new(true, None);
        let t0 = Instant::now();

        // Native: press R3 -> EnterHub
        assert_eq!(
            poller.process_mask(InputMode::Native, BIT_R3, t0),
            vec![InputAction::EnterHub]
        );
        // Holding R3 into HubHome must NOT immediately exit
        assert!(poller.process_mask(InputMode::HubHome, BIT_R3, t0 + Duration::from_millis(20)).is_empty());
        // Release R3
        assert!(poller.process_mask(InputMode::HubHome, 0, t0 + Duration::from_millis(80)).is_empty());
        // Press R3 again in HubHome -> ExitToNative
        assert_eq!(
            poller.process_mask(InputMode::HubHome, BIT_R3, t0 + Duration::from_millis(150)),
            vec![InputAction::ExitToNative]
        );
    }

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
    fn short_b_emits_back_on_release_and_lb_rb_forward_to_app() {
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

        // LB and RB in AppActive MUST forward Press & Release to apps
        assert_eq!(
            poller.process_mask(InputMode::AppActive, BIT_LB | BIT_RB, t0 + Duration::from_millis(200)),
            vec![
                InputAction::Key {
                    key: LogicalKey::Lb,
                    phase: KeyPhase::Press,
                },
                InputAction::Key {
                    key: LogicalKey::Rb,
                    phase: KeyPhase::Press,
                },
            ]
        );
        assert_eq!(
            poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(260)),
            vec![
                InputAction::Key {
                    key: LogicalKey::Lb,
                    phase: KeyPhase::Release,
                },
                InputAction::Key {
                    key: LogicalKey::Rb,
                    phase: KeyPhase::Release,
                },
            ]
        );
    }

    #[test]
    fn disable_hold_exit_forwards_b_lb_rb_immediately_and_uses_r3_short_or_hold() {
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

        // Short press R3 -> ExitToNative on release
        assert!(poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(800)).is_empty());
        assert_eq!(
            poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(900)),
            vec![InputAction::ExitToNative]
        );

        // Hold R3 >= 550ms -> ForceExitApp back to Phone Hub desktop
        assert!(poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(1000)).is_empty());
        let exit = poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(1600));
        assert_eq!(exit, vec![InputAction::ForceExitApp]);
        // Release after hold must NOT emit ExitToNative
        assert!(poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(1660)).is_empty());
    }
}
