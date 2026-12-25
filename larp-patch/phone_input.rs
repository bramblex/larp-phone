use super::*;
use larp_core::PhoneInput;

/// Pad buttons exclusively masked while Vice Phone is active (LT/RT and analog sticks pass through).
pub(super) const PHONE_HIJACK_PAD_MASK: u32 =
    A | B | X | Y | UP | DOWN | LEFT | RIGHT | LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_STICK;

/// Keyboard virtual keys exclusively masked while Vice Phone is active (PC native-phone aligned).
pub(super) const fn is_phone_hijack_vk(vk: u8) -> bool {
    matches!(
        vk,
        0x26 /* Up */
            | 0x28 /* Down */
            | 0x25 /* Left */
            | 0x27 /* Right */
            | 0x0D /* Enter -> A */
            | 0x08 /* Backspace -> B */
            | b'R' /* Fn1 -> X */
            | b'F' /* Fn2 -> Y */
            | b'Q' /* LB */
            | b'E' /* RB */
            | b'C' /* R3 / Right Stick Click (Vice Phone toggle + hold force-exit) */
    )
}

pub(super) fn phone_pad_mask(mode: larp_core::PhoneInput) -> u32 {
    match mode {
        PhoneInput::Game => 0,
        PhoneInput::Hub => PHONE_HIJACK_PAD_MASK,
        PhoneInput::Desktop | PhoneInput::DesktopCancel => PHONE_HIJACK_PAD_MASK & !B,
    }
}


/// Sample once, before menus, native actions and keyboard-to-pad mapping.
/// A captured physical press cannot become a new game press on a handoff.
#[derive(Default)]
pub(super) struct PhoneFilter {
    captured: [u32; PADS + 1], // additional slot for native HID
    keys: [u64; 4],
}

impl PhoneFilter {
    pub(super) fn sample(
        &mut self,
        pads: &mut [Option<PadState>; PADS],
        hid: Option<&mut PadState>,
        keys: &mut Vec<KeyState>,
        mode: PhoneInput,
        reserve_toggle: bool,
    ) {
        let mask = phone_pad_mask(mode) | if reserve_toggle { RIGHT_STICK } else { 0 };
        for (captured, pad) in self.captured.iter_mut()
            .zip(pads.iter_mut().map(Option::as_mut).chain([hid]))
        {
            if let Some(pad) = pad {
                *captured = (*captured | mask) & pad.buttons;
                pad.buttons &= !*captured;
            } else {
                *captured = 0;
            }
        }
        let mut held = [0u64; 4];
        keys.retain(|k| {
            let vk = k.virtual_key;
            let word = usize::from(vk / 64);
            let bit = 1u64 << (vk % 64);
            if self.keys[word] & bit != 0 || (reserve_toggle && vk == b'C')
                || (mode != PhoneInput::Game && is_phone_hijack_vk(vk))
            {
                held[word] |= bit;
                return false;
            }
            true
        });
        self.keys = held;
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn phone_hijack_holds_until_physical_release() {
        let mut filter = PhoneFilter::default();
        let mut sample = |mode, toggle, buttons, vk| {
            let pad = PadState { buttons, ..Default::default() };
            let mut pads = [None; PADS];
            pads[0] = Some(pad);
            let mut hid = pad;
            let mut keys = vec![KeyState { virtual_key: vk, ..Default::default() }];
            filter.sample(&mut pads, Some(&mut hid), &mut keys, mode, toggle);
            assert_eq!(pads[0].unwrap().buttons, hid.buttons);
            (hid.buttons, keys.len())
        };
        use PhoneInput::*;
        assert_eq!(sample(Game, true, RIGHT_STICK | A, b'C'), (A, 0));
        assert_eq!(sample(Hub, true, RIGHT_STICK | B | A | UP | MENU, 0x0d), (MENU, 0));
        assert_eq!(sample(Desktop, true, B | A | UP, 0x0d), (0, 0));
        assert_eq!(sample(Game, false, B | A | UP, 0x0d), (0, 0));
        assert_eq!(sample(Game, false, 0, b'W'), (0, 1));
        assert_eq!(sample(Desktop, true, B | A, b'W'), (B, 1));
        assert_eq!(sample(Game, false, RIGHT_STICK | A, 0x0d), (RIGHT_STICK, 1));
    }
}
