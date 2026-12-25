use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_BACK, VK_CONTROL, VK_DOWN, VK_LBUTTON, VK_LEFT, VK_MBUTTON, VK_MENU,
    VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_UP, VK_XBUTTON1, VK_XBUTTON2,
};
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT,
    XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
    XINPUT_STATE, XInputGetState,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use larp_phone_protocol::{InputDeviceMode, LogicalKey};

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
    InputModeChanged(InputDeviceMode),
    Key {
        key: LogicalKey,
        phase: KeyPhase,
        from_wheel: bool,
    },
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
    retry_pad: [Option<Instant>; 4],
    kbm_back: bool,
    repeat_due: HashMap<u32, Instant>,
    hold_down_since: Option<Instant>,
    hold_triggered: bool,
    home_exit_pressed: bool,
    disable_hold_exit: bool,
    input_mode: InputDeviceMode,
    prev_wheel_up: Option<u32>,
    prev_wheel_down: Option<u32>,
    always_allow_keyboard: bool,
    game_pid: Option<u32>,
}

impl InputPoller {
    pub fn new(always_allow_keyboard: bool, game_pid: Option<u32>) -> Self {
        Self {
            prev_mask: 0,
            retry_pad: [None; 4],
            kbm_back: false,
            repeat_due: HashMap::new(),
            hold_down_since: None,
            hold_triggered: false,
            home_exit_pressed: false,
            disable_hold_exit: false,
            input_mode: InputDeviceMode::Gamepad,
            prev_wheel_up: None,
            prev_wheel_down: None,
            always_allow_keyboard,
            game_pid,
        }
    }

    pub fn back_held(&self) -> bool {
        self.prev_mask & BIT_BACK != 0
    }

    pub fn kbm_back_held(&self) -> bool {
        self.kbm_back
    }

    pub fn input_mode(&self) -> InputDeviceMode {
        self.input_mode
    }

    #[allow(dead_code)]
    pub fn set_game_pid(&mut self, pid: Option<u32>) {
        self.game_pid = pid;
    }

    /// Legacy capability hook kept for protocol v1 compatibility.
    /// `B / Backspace` is NEVER hijacked in `AppActive`: it is always forwarded immediately
    /// to apps, while `R3 / H` always handles short-press (`ExitToNative`) and hold >= 550ms (`ForceExitApp`).
    pub fn set_disable_hold_exit(&mut self, disable: bool) {
        self.disable_hold_exit = disable;
    }

    pub fn hold_exit_uses_r3(&self) -> bool {
        true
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

    // The toggle belongs to the phone session, not an individual presented frame.
    pub fn route_actions(&mut self, actions: Vec<InputAction>, interactive: bool) -> Vec<InputAction> {
        if interactive {
            return actions;
        }
        self.repeat_due.clear();
        actions.into_iter().filter(|a| matches!(a,
            InputAction::ExitToNative | InputAction::ForceExitApp
        )).collect()
    }

    pub fn reset_hold(&mut self) {
        self.home_exit_pressed = false;
        self.hold_down_since = None;
        self.hold_triggered = false;
        self.repeat_due.clear();
    }

    pub fn poll(
        &mut self,
        mode: InputMode,
        now: Instant,
        lpst_wheel_up: Option<u32>,
        lpst_wheel_down: Option<u32>,
        lpst_input_kind: u32,
    ) -> Vec<InputAction> {
        let up_ticks = match (lpst_wheel_up, self.prev_wheel_up) {
            (Some(cur), Some(prev)) => {
                self.prev_wheel_up = Some(cur);
                cur.wrapping_sub(prev).min(4)
            }
            (Some(cur), None) => {
                self.prev_wheel_up = Some(cur);
                0
            }
            (None, _) => {
                self.prev_wheel_up = None;
                0
            }
        };
        let down_ticks = match (lpst_wheel_down, self.prev_wheel_down) {
            (Some(cur), Some(prev)) => {
                self.prev_wheel_down = Some(cur);
                cur.wrapping_sub(prev).min(4)
            }
            (Some(cur), None) => {
                self.prev_wheel_down = Some(cur);
                0
            }
            (None, _) => {
                self.prev_wheel_down = None;
                0
            }
        };

        if mode == InputMode::Closed {
            self.prev_mask = 0;
            self.kbm_back = false;
            self.reset_hold();
            if let Some(m) = InputDeviceMode::from_lpst_kind(lpst_input_kind) {
                if m != self.input_mode {
                    self.input_mode = m;
                    return vec![InputAction::InputModeChanged(m)];
                }
            }
            return Vec::new();
        }

        let (pad_mask, pad_analog, kbm_mask) = self.sample_hardware(mode, now);
        self.kbm_back = kbm_mask & BIT_BACK != 0;
        let mut actions = Vec::new();

        let next_input_mode = if pad_mask != 0 || pad_analog {
            InputDeviceMode::Gamepad
        } else if kbm_mask != 0 || up_ticks > 0 || down_ticks > 0 {
            InputDeviceMode::Kbm
        } else if let Some(m) = InputDeviceMode::from_lpst_kind(lpst_input_kind) {
            m
        } else {
            self.input_mode
        };
        if next_input_mode != self.input_mode {
            self.input_mode = next_input_mode;
            actions.push(InputAction::InputModeChanged(next_input_mode));
        }

        actions.extend(self.process_mask(mode, pad_mask | kbm_mask, now));

        if matches!(mode, InputMode::HubHome | InputMode::AppActive) {
            for _ in 0..up_ticks {
                actions.push(InputAction::Key {
                    key: LogicalKey::Up,
                    phase: KeyPhase::Press,
                    from_wheel: true,
                });
            }
            for _ in 0..down_ticks {
                actions.push(InputAction::Key {
                    key: LogicalKey::Down,
                    phase: KeyPhase::Press,
                    from_wheel: true,
                });
            }
        }
        actions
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
                // - In HubHome: release after a local press exits Vice Phone back to native phone.
                // - In AppActive (ALL apps):
                //     Hold R3 / H >= 550ms -> ForceExitApp back to Vice Phone home desktop;
                //     Short press R3 / H (release < 550ms) -> ExitToNative.
                if mode == InputMode::AppActive {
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
                        let down = self.hold_down_since.take();
                        self.hold_triggered = false;
                        if let Some(since) = down.filter(|_| !was_triggered) {
                            self.reset_hold();
                            actions.push(if now.saturating_duration_since(since) >= HOLD_BACK_THRESHOLD {
                                InputAction::ForceExitApp
                            } else {
                                InputAction::ExitToNative
                            });
                            return actions;
                        }
                    }
                } else if r3_now && !r3_prev {
                    self.home_exit_pressed = true;
                    return actions;
                } else if !r3_now && r3_prev && self.home_exit_pressed {
                    self.reset_hold();
                    actions.push(InputAction::ExitToNative);
                    return actions;
                }

                // Back (B / Backspace) handling:
                // NEVER hijacked for hold-exit! Always forwarded immediately to apps (Press + Release)
                // and in HubHome immediately emits LogicalKey::Back on Press.
                let b_now = (mask & BIT_BACK) != 0;
                let b_prev = (prev & BIT_BACK) != 0;

                if mode == InputMode::AppActive {
                    if b_now && !b_prev {
                        actions.push(InputAction::Key {
                            key: LogicalKey::Back,
                            phase: KeyPhase::Press,
                            from_wheel: false,
                        });
                    } else if !b_now && b_prev {
                        actions.push(InputAction::Key {
                            key: LogicalKey::Back,
                            phase: KeyPhase::Release,
                            from_wheel: false,
                        });
                    }
                } else {
                    self.hold_down_since = None;
                    self.hold_triggered = false;
                    if b_now && !b_prev {
                        actions.push(InputAction::Key {
                            key: LogicalKey::Back,
                            phase: KeyPhase::Press,
                            from_wheel: false,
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
                            from_wheel: false,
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
                                    from_wheel: false,
                                });
                                self.repeat_due.insert(bit, now + REPEAT_INTERVAL);
                            }
                        }
                    } else if !pressed && was {
                        self.repeat_due.remove(&bit);
                        actions.push(InputAction::Key {
                            key,
                            phase: KeyPhase::Release,
                            from_wheel: false,
                        });
                    } else {
                        self.repeat_due.remove(&bit);
                    }
                }
            }
        }

        actions
    }

    fn sample_hardware(&mut self, mode: InputMode, now: Instant) -> (u32, bool, u32) {
        let mut pad_mask = 0u32;
        let mut pad_analog = false;

        // 1. XInput pads (slots 0..4)
        let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
        for slot in 0..4u32 {
            // Disconnected XInput slots can stall a poll during device discovery.
            let retry = &mut self.retry_pad[slot as usize];
            if retry.is_some_and(|deadline| now < deadline) { continue; }
            let res = unsafe { XInputGetState(slot, &mut state) };
            *retry = (res == 1167 /* ERROR_DEVICE_NOT_CONNECTED */)
                .then_some(now + Duration::from_millis(500));
            if res == 0 {
                let g = state.Gamepad;
                let b = g.wButtons;
                if (b & XINPUT_GAMEPAD_DPAD_UP as u16) != 0 { pad_mask |= BIT_UP; }
                if (b & XINPUT_GAMEPAD_DPAD_DOWN as u16) != 0 { pad_mask |= BIT_DOWN; }
                if (b & XINPUT_GAMEPAD_DPAD_LEFT as u16) != 0 { pad_mask |= BIT_LEFT; }
                if (b & XINPUT_GAMEPAD_DPAD_RIGHT as u16) != 0 { pad_mask |= BIT_RIGHT; }
                if (b & XINPUT_GAMEPAD_A as u16) != 0 { pad_mask |= BIT_CONFIRM; }
                if (b & XINPUT_GAMEPAD_B as u16) != 0 { pad_mask |= BIT_BACK; }
                if (b & XINPUT_GAMEPAD_X as u16) != 0 { pad_mask |= BIT_FN1; }
                if (b & XINPUT_GAMEPAD_Y as u16) != 0 { pad_mask |= BIT_FN2; }
                if (b & XINPUT_GAMEPAD_LEFT_SHOULDER as u16) != 0 { pad_mask |= BIT_LB; }
                if (b & XINPUT_GAMEPAD_RIGHT_SHOULDER as u16) != 0 { pad_mask |= BIT_RB; }
                if (b & XINPUT_GAMEPAD_RIGHT_THUMB as u16) != 0 { pad_mask |= BIT_R3; }
                if b != 0
                    || g.bLeftTrigger > 48
                    || g.bRightTrigger > 48
                    || g.sThumbLX.saturating_abs() > 10_000
                    || g.sThumbLY.saturating_abs() > 10_000
                    || g.sThumbRX.saturating_abs() > 10_000
                    || g.sThumbRY.saturating_abs() > 10_000
                {
                    pad_analog = true;
                }
            }
        }

        // 2. Keyboard & Mouse (PC native-phone aligned; only when GTA6/larp is foreground or always-open)
        let mut kbm_mask = 0u32;
        if self.should_read_keyboard() {
            let mod_held = key_down(VK_MENU as i32) || key_down(VK_CONTROL as i32);
            if !mod_held {
                if key_down(VK_UP as i32) { kbm_mask |= BIT_UP; }
                if key_down(VK_DOWN as i32) { kbm_mask |= BIT_DOWN; }
                if key_down(VK_LEFT as i32) { kbm_mask |= BIT_LEFT; }
                if key_down(VK_RIGHT as i32) { kbm_mask |= BIT_RIGHT; }
                if key_down(VK_RETURN as i32) { kbm_mask |= BIT_CONFIRM; }
                if key_down(VK_BACK as i32) { kbm_mask |= BIT_BACK; }
                if key_down(b'R' as i32) { kbm_mask |= BIT_FN1; }
                if key_down(b'F' as i32) { kbm_mask |= BIT_FN2; }
                if key_down(b'Q' as i32) { kbm_mask |= BIT_LB; }
                if key_down(b'E' as i32) { kbm_mask |= BIT_RB; }
                if key_down(b'C' as i32) { kbm_mask |= BIT_R3; }
                // Mouse toggle (MMB) works in both Native (enter) and HubHome/AppActive (exit/hold force-exit)
                if key_down(VK_MBUTTON as i32) { kbm_mask |= BIT_R3; }
                // Mouse action buttons only sampled while Vice Phone owns input (never during Native gameplay)
                if matches!(mode, InputMode::HubHome | InputMode::AppActive) {
                    if key_down(VK_LBUTTON as i32) { kbm_mask |= BIT_CONFIRM; }
                    if key_down(VK_RBUTTON as i32) { kbm_mask |= BIT_BACK; }
                    if key_down(VK_XBUTTON1 as i32) { kbm_mask |= BIT_LB; }
                    if key_down(VK_XBUTTON2 as i32) { kbm_mask |= BIT_RB; }
                }
            }
        }

        (pad_mask, pad_analog, kbm_mask)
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
        // Fallback: allow if foreground window belongs to a supported host process (`larp.exe` / `vodka.exe`)
        is_pid_game_host(fg_pid)
    }
}

fn key_down(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

fn is_pid_game_host(pid: u32) -> bool {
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
    is_supported_game_exe_path(&path)
}

fn is_supported_game_exe_path(path_lower: &str) -> bool {
    path_lower.ends_with("\\larp.exe")
        || path_lower.ends_with("/larp.exe")
        || path_lower.ends_with("\\vodka.exe")
        || path_lower.ends_with("/vodka.exe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3_survives_gaps_without_forwarding_hidden_app_keys() {
        for mode in [InputMode::HubHome, InputMode::AppActive] {
            for gap in 0..3 {
                let mut p = InputPoller::new(true, None);
                let t = Instant::now();
                let mut seen = Vec::new();
                for (i, mask) in [BIT_R3, BIT_R3, 0, 0].into_iter().enumerate() {
                    let actions = p.process_mask(mode, mask, t + Duration::from_millis(i as u64 * 30));
                    seen.extend(p.route_actions(actions, i != gap));
                }
                assert_eq!(seen, [InputAction::ExitToNative], "{mode:?} gap {gap}");
            }
        }
        let mut p = InputPoller::new(true, None);
        let t = Instant::now();
        let keys = p.process_mask(InputMode::AppActive, BIT_CONFIRM, t);
        assert!(p.route_actions(keys, false).is_empty());
        p.process_mask(InputMode::AppActive, BIT_R3, t);
        let held = p.process_mask(InputMode::AppActive, BIT_R3, t + HOLD_BACK_THRESHOLD);
        assert_eq!(p.route_actions(held, false), [InputAction::ForceExitApp]);
        assert!(p.process_mask(InputMode::HubHome, 0, t + HOLD_BACK_THRESHOLD).is_empty());
    }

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
        // Exit on release so the toggle cannot leak while still held.
        assert!(poller.process_mask(InputMode::HubHome, BIT_R3, t0 + Duration::from_millis(150)).is_empty());
        assert_eq!(
            poller.process_mask(InputMode::HubHome, 0, t0 + Duration::from_millis(200)),
            vec![InputAction::ExitToNative]
        );
    }

    #[test]
    fn b_is_never_hijacked_and_forwards_press_release_immediately() {
        let mut poller = InputPoller::new(true, None);
        let t0 = Instant::now();

        // Even with default caps (`disable_hold_exit == false`), pressing B in AppActive
        // MUST emit Back Press immediately and NEVER trigger ForceExitApp when held.
        assert_eq!(
            poller.process_mask(InputMode::AppActive, BIT_BACK, t0),
            vec![InputAction::Key {
                key: LogicalKey::Back,
                phase: KeyPhase::Press,
                from_wheel: false,
            }]
        );
        assert!(poller.process_mask(InputMode::AppActive, BIT_BACK, t0 + Duration::from_millis(700)).is_empty());
        assert!(poller.hold_back_progress(t0 + Duration::from_millis(700)).is_none());
        assert_eq!(
            poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(760)),
            vec![InputAction::Key {
                key: LogicalKey::Back,
                phase: KeyPhase::Release,
                from_wheel: false,
            }]
        );

        // LB and RB in AppActive MUST forward Press & Release to apps
        assert_eq!(
            poller.process_mask(InputMode::AppActive, BIT_LB | BIT_RB, t0 + Duration::from_millis(800)),
            vec![
                InputAction::Key {
                    key: LogicalKey::Lb,
                    phase: KeyPhase::Press,
                    from_wheel: false,
                },
                InputAction::Key {
                    key: LogicalKey::Rb,
                    phase: KeyPhase::Press,
                    from_wheel: false,
                },
            ]
        );
        assert_eq!(
            poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(860)),
            vec![
                InputAction::Key {
                    key: LogicalKey::Lb,
                    phase: KeyPhase::Release,
                    from_wheel: false,
                },
                InputAction::Key {
                    key: LogicalKey::Rb,
                    phase: KeyPhase::Release,
                    from_wheel: false,
                },
            ]
        );
    }

    #[test]
    fn release_crossing_the_hold_threshold_force_exits() {
        let mut p = InputPoller::new(true, None);
        let t = Instant::now();
        p.process_mask(InputMode::AppActive, BIT_R3, t);
        p.process_mask(InputMode::AppActive, BIT_R3, t + Duration::from_millis(545));
        assert_eq!(
            p.process_mask(InputMode::AppActive, 0, t + Duration::from_millis(555)),
            vec![InputAction::ForceExitApp]
        );
    }

    #[test]
    fn r3_short_exits_to_native_and_hold_force_exits_app_in_all_apps() {
        let mut poller = InputPoller::new(true, None);
        assert!(poller.hold_exit_uses_r3());
        let t0 = Instant::now();

        // Short press R3 in AppActive -> ExitToNative on release
        assert!(poller.process_mask(InputMode::AppActive, BIT_R3, t0).is_empty());
        assert_eq!(
            poller.process_mask(InputMode::AppActive, 0, t0 + Duration::from_millis(120)),
            vec![InputAction::ExitToNative]
        );

        // Hold R3 >= 550ms in AppActive -> progress shown, then ForceExitApp back to home desktop
        assert!(poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(200)).is_empty());
        assert!(poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(450)).is_empty());
        assert!(poller.hold_back_progress(t0 + Duration::from_millis(450)).is_some());
        assert_eq!(
            poller.process_mask(InputMode::AppActive, BIT_R3, t0 + Duration::from_millis(800)),
            vec![InputAction::ForceExitApp]
        );

        // Continuing to hold R3 into HubHome after ForceExitApp, then releasing, must NOT trigger ExitToNative
        assert!(poller.process_mask(InputMode::HubHome, BIT_R3, t0 + Duration::from_millis(840)).is_empty());
        assert!(poller.process_mask(InputMode::HubHome, 0, t0 + Duration::from_millis(900)).is_empty());
    }
}
