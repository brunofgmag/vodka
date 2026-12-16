//! The pause menu's **Exit Game** (Pause → Game) on retail build 1.0.2.1
//! (`b99f876b`, RVAs from preferred base `0x140000000`): the item is shown,
//! and choosing it ends the title the way the window's close button does
//! instead of loading the last save.
//!
//! Ported from ReVIctory (`ReTerryDavis/ReVIctory`: `victory-hle`
//! `exit_game.rs`, and hook 7 of `victory-loader` `graphics_menu.rs`), which
//! ported the quit path from gamingwithhomie/larp #613 (GPL-3.0-or-later).
//!
//! Two pieces:
//!
//! - **Quit, not reload.** The title's interface has a whole quit path: the
//!   Game page's Exit item, a "Quit Game" warning, then a
//!   `StateDispatchScriptEvent` that sends the scripts `EXIT_GAME`. A console
//!   has nowhere to quit to, so there the scripts load the last save again.
//!   That state's enter function (slot 8 of its vtable) hands the state's
//!   hash (`+0x20`) to the script event manager; the slot gets ours, which
//!   ends the title for `EXIT_GAME` ([`lifecycle::end_title`]: suspended,
//!   saves drained, then the process ends) and calls the title's function for
//!   every other event (Store, Photo Mode, New Game).
//! - **Shown.** The pause menu builds the Game page with
//!   `SetExitGameVisible(this, r14d)` (`0x142356cc5: call 0x1423ad380`), which
//!   is 0 on this build. That call gets a [`callhook`] routine that makes the
//!   flag 1.
//!
//! The quit path is installed first and the item is shown only when it is:
//! shown without it, Exit Game would reload the last save. Every byte is
//! checked before anything is written; anything unexpected leaves the title
//! alone and is logged. `LARP_EXIT_GAME=0` leaves both to the title.
//!
//! [`lifecycle::end_title`]: crate::modules::lifecycle::end_title

use std::sync::atomic::{AtomicUsize, Ordering};

use larp_loader::callhook::{self, Regs};

const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// The state's enter function in its vtable (RVA) and the function that slot
/// holds.
struct Layout {
    /// Where the vtable's slot is (RVA).
    slot_at: usize,
    /// The enter function the slot must hold (RVA).
    enter_at: usize,
    /// That function's prologue.
    enter_prologue: &'static [u8],
}

/// `StateDispatchScriptEvent`'s vtable, slot 8 (`0x1462f1010`), holds the
/// function at `0x1427dd320` (`push rsi; push rdi; sub rsp,38h;
/// lea rdi,[rsp+20h]`).
const TITLE: Layout = Layout {
    slot_at: 0x062f_1010,
    enter_at: 0x027d_d320,
    enter_prologue: &[
        0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0x48, 0x8D, 0x7C, 0x24, 0x20,
    ],
};

/// Where the state keeps the event's hash.
const HASH_AT: usize = 0x20;
/// `joaat("exit_game")` (RAGE hashes are lower-case).
const EXIT_GAME: u32 = 0xF352_993A;

/// `0x142356cbf: mov rcx, rsi ; mov edx, r14d`, then the call below.
const SHOW_SETUP_AT: usize = 0x0235_6cbf;
const SHOW_SETUP: [u8; 6] = [0x48, 0x89, 0xF1, 0x44, 0x89, 0xF2];
/// `0x142356cc5: call SetExitGameVisible` (`0x1423ad380`).
const SHOW_CALL_SITE: usize = SHOW_SETUP_AT + SHOW_SETUP.len();
const SET_EXIT_GAME_VISIBLE: usize = 0x023a_d380;

/// The title's enter function (0: not hooked).
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// What ends the title (0: not hooked).
static END: AtomicUsize = AtomicUsize::new(0);

/// The enter function (1.0.2.1, `0x1427dd320`) reads only `rcx` (the state)
/// and returns what the script event dispatch it ends with returns (`eax`:
/// 1 once the event is queued), so the whole of `rax` is passed back.
type Enter = unsafe extern "system" fn(*mut u8) -> usize;
type End = extern "system" fn();
/// What the enter function returns for an event it has dealt with.
const HANDLED: usize = 1;

/// On unless `LARP_EXIT_GAME=0`.
fn wanted(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// Shows the pause menu's Exit Game and makes it end the title, on build
/// 1.0.2.1 (see the module). Call before the title starts running.
pub fn install_for(blake3_hex: &str, base: usize) {
    if !wanted(std::env::var("LARP_EXIT_GAME").ok().as_deref()) {
        tracing::info!("pause menu: Exit Game left to the title (LARP_EXIT_GAME=0)");
        return;
    }
    if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        tracing::info!("pause menu: Exit Game left to the title (no hooks for this build)");
        return;
    }
    // SAFETY: the mapped image of build 1.0.2.1; no title thread runs yet.
    if let Err(why) = unsafe { patch(base, &TITLE) } {
        tracing::warn!(
            slot = format_args!("{:#x}", TITLE.slot_at),
            why,
            "pause menu: the script event state is not the one expected; Exit Game left to the title"
        );
        return;
    }
    // SAFETY: inside the image of build 1.0.2.1.
    let setup = unsafe {
        std::slice::from_raw_parts((base + SHOW_SETUP_AT) as *const u8, SHOW_SETUP.len())
    };
    if setup != SHOW_SETUP {
        tracing::warn!(
            found = format_args!("{setup:02x?}"),
            "pause menu: Exit Game ends the title, but the code that shows it differs; not shown"
        );
        return;
    }
    // SAFETY: `redirect_call` checks the call before writing; no title thread runs yet.
    match unsafe {
        callhook::redirect_call(base + SHOW_CALL_SITE, base + SET_EXIT_GAME_VISIBLE, show)
    } {
        Ok(()) => tracing::info!(
            "pause menu: Exit Game shown under Game and ends the title (LARP_EXIT_GAME=0 leaves it to the title)"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "pause menu: Exit Game ends the title, but could not be shown"
        ),
    }
}

/// Before `SetExitGameVisible(this, visible)`: visible.
unsafe extern "C" fn show(regs: *mut Regs) {
    // SAFETY: the thunk's saved registers, restored into the call after this.
    unsafe { (*regs).rdx = 1 };
}

/// Ends the title as its window's close button does.
extern "system" fn end() {
    crate::modules::lifecycle::end_title("Exit Game in the pause menu", Box::new(|| {}));
}

/// Slot 8 of the state's vtable: ends the title for `EXIT_GAME`, and calls the
/// title's function for every other event, passing back what it returns.
unsafe extern "system" fn entered(state: *mut u8) -> usize {
    // SAFETY: the title calls slot 8 with its state object, which holds the
    // event's hash at `+0x20`.
    let hash = unsafe { (state.add(HASH_AT) as *const u32).read_unaligned() };
    if hash == EXIT_GAME {
        let end = END.load(Ordering::Acquire);
        if end != 0 {
            tracing::info!(
                "pause menu: Exit Game chosen; ending the title as its window's close button does"
            );
            // SAFETY: what `patch` stored, a function of that signature.
            unsafe { std::mem::transmute::<usize, End>(end)() };
            return HANDLED;
        }
    }
    let original = ORIGINAL.load(Ordering::Acquire);
    // SAFETY: the function the slot held, called as the title would have.
    unsafe { std::mem::transmute::<usize, Enter>(original)(state) }
}

/// Puts [`entered`] in `layout`'s slot, after checking that the slot holds the
/// expected function and that function's prologue. Changes nothing otherwise.
///
/// # Safety
/// `base` is the mapped, relocated image `layout` describes, and no thread
/// runs the slot yet.
unsafe fn patch(base: usize, layout: &Layout) -> Result<(), &'static str> {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

    let slot = (base + layout.slot_at) as *mut usize;
    // SAFETY: both RVAs lie inside the image (the caller's promise).
    let (held, prologue) = unsafe {
        (
            slot.read_unaligned(),
            std::slice::from_raw_parts(
                (base + layout.enter_at) as *const u8,
                layout.enter_prologue.len(),
            ),
        )
    };
    if held != base + layout.enter_at {
        return Err("the vtable slot holds another function");
    }
    if prologue != layout.enter_prologue {
        return Err("the enter function's prologue differs");
    }
    let len = std::mem::size_of::<usize>();
    let mut old = 0u32;
    // SAFETY: one pointer-sized slot of the image's data.
    if unsafe { VirtualProtect(slot.cast(), len, PAGE_READWRITE, &mut old) } == 0 {
        return Err("the vtable slot could not be made writable");
    }
    ORIGINAL.store(held, Ordering::Release);
    END.store(end as End as usize, Ordering::Release);
    // SAFETY: the slot is writable now; no thread runs it yet.
    unsafe {
        slot.write_unaligned(entered as Enter as usize);
        VirtualProtect(slot.cast(), len, old, &mut old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// `joaat` (RAGE's lower-case Jenkins one-at-a-time), as the title hashes
    /// event names.
    fn joaat(s: &str) -> u32 {
        let mut h = 0u32;
        for b in s.bytes() {
            h = h.wrapping_add(u32::from(b));
            h = h.wrapping_add(h << 10);
            h ^= h >> 6;
        }
        h = h.wrapping_add(h << 3);
        h ^= h >> 11;
        h.wrapping_add(h << 15)
    }

    #[test]
    fn the_event_hash_is_joaat_of_the_lower_case_name() {
        assert_eq!(joaat("exit_game"), EXIT_GAME);
    }

    #[test]
    fn the_switch_is_on_unless_asked_off() {
        assert!(wanted(None));
        assert!(wanted(Some("1")));
        assert!(wanted(Some("no")));
        assert!(!wanted(Some("0")));
        assert!(!wanted(Some(" 0 ")));
    }

    #[test]
    fn the_show_site_is_the_call_after_its_setup() {
        assert_eq!(SHOW_CALL_SITE, 0x0235_6cc5);
        // `e8 b6 66 05 00` at the site reaches `SetExitGameVisible`.
        let call = [0xE8, 0xB6, 0x66, 0x05, 0x00];
        assert!(callhook::is_call_to(
            &call,
            SHOW_CALL_SITE,
            SET_EXIT_GAME_VISIBLE
        ));
    }

    #[test]
    fn show_makes_the_item_visible() {
        let mut regs = Regs {
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rdx: 0,
            rcx: 7,
            rax: 0,
            flags: 0,
            ret: 0,
        };
        // SAFETY: registers of ours.
        unsafe { show(&mut regs) };
        assert_eq!(regs.rdx, 1);
        assert_eq!(regs.rcx, 7, "`this` is left as it was");
    }

    /// A small synthetic image with the layout `TITLE` describes, at test
    /// sizes: 0x100 is the slot, 0x200 the enter function and its prologue.
    const SMALL: Layout = Layout {
        slot_at: 0x100,
        enter_at: 0x200,
        enter_prologue: TITLE.enter_prologue,
    };

    fn small_image() -> Vec<u8> {
        let mut image = vec![0u8; 0x400];
        let base = image.as_ptr() as usize;
        image[SMALL.slot_at..SMALL.slot_at + 8]
            .copy_from_slice(&(base + SMALL.enter_at).to_le_bytes());
        image[SMALL.enter_at..SMALL.enter_at + SMALL.enter_prologue.len()]
            .copy_from_slice(SMALL.enter_prologue);
        image
    }

    static END_CALLED: AtomicU32 = AtomicU32::new(0);
    static ORIGINAL_CALLED: AtomicU32 = AtomicU32::new(0);

    extern "system" fn counting_end() {
        END_CALLED.fetch_add(1, Ordering::SeqCst);
    }

    /// What the stand-in for the title's enter function returns.
    const ORIGINAL_RESULT: usize = 0x5EED;

    unsafe extern "system" fn counting_original(_: *mut u8) -> usize {
        ORIGINAL_CALLED.fetch_add(1, Ordering::SeqCst);
        ORIGINAL_RESULT
    }

    /// The slot is patched, `EXIT_GAME` ends the title, and every other event
    /// reaches the function the slot held.
    #[test]
    fn exit_game_ends_the_title_and_other_events_reach_the_title() {
        let image = small_image();
        let base = image.as_ptr() as usize;
        // SAFETY: a synthetic image: no thread runs the slot.
        let done = unsafe { patch(base, &SMALL) };
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(
            // SAFETY: inside the small image.
            unsafe { (image.as_ptr().add(SMALL.slot_at) as *const usize).read_unaligned() },
            entered as Enter as usize
        );
        assert_eq!(ORIGINAL.load(Ordering::Acquire), base + SMALL.enter_at);
        assert_eq!(END.load(Ordering::Acquire), end as End as usize);
        // The test's own end: the real one would end this process.
        END.store(counting_end as End as usize, Ordering::Release);

        let mut state = [0u8; HASH_AT + 4];
        state[HASH_AT..].copy_from_slice(&EXIT_GAME.to_le_bytes());
        // SAFETY: a state of ours with the hash where the title keeps it.
        assert_eq!(unsafe { entered(state.as_mut_ptr()) }, HANDLED);
        assert_eq!(END_CALLED.load(Ordering::SeqCst), 1);
        assert_eq!(ORIGINAL_CALLED.load(Ordering::SeqCst), 0);

        // Every other event goes to the title's own function, and what it
        // returns comes back.
        ORIGINAL.store(counting_original as Enter as usize, Ordering::Release);
        state[HASH_AT..].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        // SAFETY: as above.
        assert_eq!(unsafe { entered(state.as_mut_ptr()) }, ORIGINAL_RESULT);
        assert_eq!(END_CALLED.load(Ordering::SeqCst), 1);
        assert_eq!(ORIGINAL_CALLED.load(Ordering::SeqCst), 1);
    }

    /// Another build, or a different function at the slot: left alone.
    #[test]
    fn another_build_is_left_alone() {
        let mut image = small_image();
        let base = image.as_ptr() as usize;
        image[SMALL.slot_at..SMALL.slot_at + 8].copy_from_slice(&0u64.to_le_bytes());
        // SAFETY: a synthetic image no thread runs.
        assert!(unsafe { patch(base, &SMALL) }.is_err());
        assert_eq!(image[SMALL.slot_at..SMALL.slot_at + 8], [0; 8]);

        // The slot holds it, but its prologue is not the expected one.
        let mut image = small_image();
        let base = image.as_ptr() as usize;
        image[SMALL.enter_at] ^= 0xFF;
        // SAFETY: as above.
        assert!(unsafe { patch(base, &SMALL) }.is_err());
        assert_eq!(
            // SAFETY: inside the small image.
            unsafe { (image.as_ptr().add(SMALL.slot_at) as *const usize).read_unaligned() },
            base + SMALL.enter_at,
            "the slot is untouched"
        );
    }
}
