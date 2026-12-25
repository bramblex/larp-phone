//! Native input ownership, independent of whether the phone texture is drawn.
//! Read the same mapper snapshot as LarpCity direct actions, under the title lock.
use std::sync::atomic::{AtomicUsize, Ordering};

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
static BASE: AtomicUsize = AtomicUsize::new(0);
pub(super) const UPDATE_CALL: usize = 0x041c_b928;
pub(super) const UPDATE_TARGET: usize = 0x041c_b9e0;
const CONTEXT_TOP: usize = 0x041c_b7a0;
const CONTEXT_SLOTS: usize = 0x0ab7_8814;
const CONTEXT_USER: usize = 0x0ab7_a315;

/// # Safety
/// Called before startup on the mapped image matching the original hash.
/// Larp direct actions already own this call site and publish their snapshot instead.
pub unsafe fn install(hash: &str, base: usize) {
    if !hash.eq_ignore_ascii_case(BUILD) { return; }
    // SAFETY: same verified build and call target as the direct action mapper.
    match unsafe { larp_loader::callhook::redirect_call(base + UPDATE_CALL, base + UPDATE_TARGET, sample) } {
        Ok(()) => BASE.store(base, Ordering::Release),
        Err(err) => tracing::warn!(%err, "phone context unavailable; phone input disabled"),
    }
}

unsafe extern "C" fn sample(_: *mut larp_loader::callhook::Regs) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 { return; }
    // SAFETY: the callback runs inside the verified mapper update.
    let (contexts, count) = unsafe { contexts_at_input_tick(base) };
    publish(&contexts[..count]);
}

pub(super) unsafe fn contexts_at_input_tick(base: usize) -> ([u32; 0x100], usize) {
    // SAFETY: installation verified the title hash; the mapper lock is held by the title.
    unsafe {
        let slots = ((base + CONTEXT_SLOTS) as *const u32).read_unaligned().min(0x100);
        let user = u32::from(((base + CONTEXT_USER) as *const u8).read());
        let top: unsafe extern "C" fn(*mut u32, u32, u32) = std::mem::transmute(base + CONTEXT_TOP);
        let mut contexts = [0; 0x100];
        let mut count = 0;
        for slot in 0..slots {
            let mut hash = 0;
            top(&mut hash, user, slot);
            if hash != 0 { contexts[count] = hash; count += 1; }
        }
        (contexts, count)
    }
}


pub(super) fn publish(contexts: &[u32]) {
    larp_core::set_phone_context(is_phone(contexts));
}

// Match the phone branch and higher priority scenes of LarpCity scene_from_contexts.
// An incoming call has its own native answer/decline controls.
fn is_phone(contexts: &[u32]) -> bool {
    contexts.iter().any(|h| matches!(*h, 0x908c_e3b8 | 0xeac5_f72d | 0x8887_6a14 | 0x3086_6295 | 0x7f93_b6f9))
        && !contexts.contains(&0x4ee8_38ec)
        && !contexts.contains(&PHOTO_MODE)
        && !contexts.contains(&DOCUMENT_MENUS)
        && !(contexts.contains(&ON_FOOT) && contexts.contains(&0x2582_3d28)
            && !contexts.contains(&0x4418_df2d) && !contexts.contains(&0xd60d_9673))
}

const PHOTO_MODE: u32 = 0xe1b6886f; // PhotoMode
const DOCUMENT_MENUS: u32 = 0xe6a1a134; // DocumentMenus
const ON_FOOT: u32 = 0xf5a638b9; // OnFoot

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phone_hijack_needs_native_phone_controls() {
        assert!(!is_phone(&[]));
        assert!(!is_phone(&[ON_FOOT, 0x12345678]));
        for phone in [0x908c_e3b8, 0xeac5_f72d, 0x8887_6a14, 0x3086_6295, 0x7f93_b6f9] {
            assert!(is_phone(&[ON_FOOT, phone]));
            for overlay in [PHOTO_MODE, DOCUMENT_MENUS, 0x4ee8_38ec, 0x2582_3d28] {
                assert!(!is_phone(&[ON_FOOT, phone, overlay]));
            }
        }
    }
}
