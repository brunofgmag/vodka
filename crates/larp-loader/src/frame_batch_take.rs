//! Recovery for a frame batch take that finds the title's context pool empty.
//!
//! Each parallel batch of the title's job graph takes a context from a fixed
//! pool, popping the pool's lock-free free list; when the list reads empty the
//! take jumps to an `int3`, fatal without a debugger. The console never drains
//! the pool, but a hitch can hold every context for a few milliseconds, and a
//! batch begun during it breaks.
//!
//! Only that breakpoint is caught: the take's own empty test (the free list's
//! index in `eax`, and `rsi` as the take sets it before the test), not the
//! take's other jump to the same `int3`. The take is sent back to its own
//! test, which reloads the pool, once a context is free again; when none comes
//! back within [`WAIT_MOST`], the breakpoint goes on as it did.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{EXCEPTION_BREAKPOINT, GetLastError, SetLastError};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_RECORD, ReadProcessMemory,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The image this recovery is written for.
const TITLE_HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// The image's pointer to the pool, and in the pool the free list's head
/// (`u64`, changed with `lock cmpxchg`): the first free context's index in the
/// [`FREE_INDEX`] bits, [`FREE_NONE`] there when none is free.
const POOL_POINTER: usize = 0x99a_ad38;
const FREE_HEAD: usize = 0x20;
const FREE_INDEX: u64 = 0x1_ffff;
const FREE_NONE: u64 = 0x1_fffe;

/// The take's test of the head, and the `int3` it jumps to when the head
/// reads empty.
const RETEST_RVA: usize = 0x8f_6607;
const RETEST_CODE: [u8; 22] = [
    0x48, 0x8b, 0x0d, 0x2a, 0x47, 0x0b, 0x09, 0x48, 0x8b, 0x41, 0x20, 0x3d, 0xfe, 0xff, 0x01, 0x00,
    0x0f, 0x84, 0xca, 0x01, 0x00, 0x00,
];
const BREAK_RVA: usize = 0x8f_67e7;

/// `rsi` on the way from the test: `movabs rsi, 0xFFFFFFFF00000000` at
/// `+0x8f65d6`. The take's other jump to the same `int3` (no storage, after a
/// context was taken) has 0 and is left alone.
const EMPTY_RSI: u64 = 0xffff_ffff_0000_0000;

/// How long a take waits for a context. In play one comes back within a few
/// milliseconds.
const WAIT_MOST: Duration = Duration::from_secs(5);

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);

/// Enables the recovery for one mapped image. Call before running title code,
/// with the original title hash and the mapped base.
pub fn enable_frame_batch_take(hash: &str, base: usize) -> bool {
    let enabled = hash == TITLE_HASH && matches_image(base);
    TITLE_BASE.store(if enabled { base } else { 0 }, Ordering::Relaxed);
    enabled
}

fn matches_image(base: usize) -> bool {
    base != 0 && base.checked_add(RETEST_RVA).and_then(read::<22>) == Some(RETEST_CODE)
}

fn read<const N: usize>(address: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    let mut copied = 0;
    // SAFETY: the OS checks the source range. The destination is a live N-byte array.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const _,
            bytes.as_mut_ptr().cast(),
            N,
            &mut copied,
        )
    };
    (ok != 0 && copied == N).then_some(bytes)
}

fn word(address: usize) -> Option<u64> {
    read::<8>(address).map(u64::from_le_bytes)
}

/// Whether the pool's free list holds a context.
fn free(base: usize) -> bool {
    let Some(pool) = base.checked_add(POOL_POINTER).and_then(word) else {
        return false;
    };
    let Ok(pool) = usize::try_from(pool) else {
        return false;
    };
    pool.checked_add(FREE_HEAD)
        .and_then(word)
        .is_some_and(|head| head & FREE_INDEX != FREE_NONE)
}

pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    let base = TITLE_BASE.load(Ordering::Relaxed);
    base != 0 && recover_within(base, fault, ctx, WAIT_MOST)
}

fn recover_within(
    base: usize,
    fault: &EXCEPTION_RECORD,
    ctx: &mut CONTEXT,
    most: Duration,
) -> bool {
    // Reported at the `int3` or just past it.
    let at = (fault.ExceptionAddress as usize).wrapping_sub(base);
    if fault.ExceptionCode != EXCEPTION_BREAKPOINT
        || (at != BREAK_RVA && at != BREAK_RVA + 1)
        || ctx.Rax & FREE_INDEX != FREE_NONE
        || ctx.Rsi != EMPTY_RSI
        || !matches_image(base)
    {
        return false;
    }
    // The wait, the reads and the log lines run between any two of the title's
    // instructions, so the thread's last error is put back as it was before the
    // take resumes: after the log lines, since a log sink that writes a file can
    // set a last error while emitting.
    // SAFETY: plain read and write of the calling thread's own value.
    let last = unsafe { GetLastError() };
    let started = Instant::now();
    let free = wait_for_free(base, most);
    let waited = started.elapsed();
    // The batch's kind is still in r8 (the take's third argument).
    let kind = ctx.R8 as u32;
    if free {
        let us = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
        let longest = LONGEST_US.fetch_max(us, Ordering::Relaxed).max(us);
        let n = CAUGHT.fetch_add(1, Ordering::Relaxed) + 1;
        if said(n) {
            tracing::info!(
                "frame batch pool: a take (kind {kind:#x}) found it empty; a context came back after {} ms and the \
                 take goes on, where the title would break ({n} so far, the longest wait {} ms)",
                waited.as_millis(),
                longest / 1000
            );
        }
    } else {
        tracing::error!(
            "frame batch pool: a take (kind {kind:#x}) found it empty and no context came back in {} ms; the title \
             breaks",
            most.as_millis()
        );
    }
    // SAFETY: as above.
    unsafe { SetLastError(last) };
    if !free {
        return false;
    }
    ctx.Rip = (base + RETEST_RVA) as u64;
    true
}

/// Empty takes recovered so far, and the longest wait among them.
static CAUGHT: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);

/// Whether the `n`th recovered take (from 1) is logged: the first few, then
/// one in a hundred.
fn said(n: u64) -> bool {
    n <= 8 || n.is_multiple_of(100)
}

fn wait_for_free(base: usize, most: Duration) -> bool {
    let start = Instant::now();
    loop {
        if free(base) {
            return true;
        }
        if start.elapsed() >= most {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: usize = size_of::<u64>();

    /// A log sink that sets the thread's last error while it emits, as one
    /// writing a file can, so a restore made before the log lines leaves this
    /// value instead of the one the test seeded.
    struct Clobbering;

    impl tracing::Subscriber for Clobbering {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, _event: &tracing::Event<'_>) {
            // SAFETY: this thread's own last error.
            unsafe { SetLastError(0xdead_beef) };
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// `f` with [`Clobbering`] as this thread's log sink.
    fn clobbering<T>(f: impl FnOnce() -> T) -> T {
        tracing::subscriber::with_default(Clobbering, f)
    }

    #[test]
    fn recovers_only_the_empty_frame_batch_take() {
        // The take's test in a stand-in image, whose pool pointer leads to a
        // pool whose free list the test reads.
        let mut image = vec![0u8; POOL_POINTER + SLOT];
        image.resize(image.len().max(RETEST_RVA + RETEST_CODE.len()), 0);
        image[RETEST_RVA..RETEST_RVA + RETEST_CODE.len()].copy_from_slice(&RETEST_CODE);
        let mut pool = [0u64; FREE_HEAD / SLOT + 1];
        let base = image.as_mut_ptr() as usize;
        image[POOL_POINTER..POOL_POINTER + SLOT]
            .copy_from_slice(&(pool.as_mut_ptr() as u64).to_le_bytes());
        pool[FREE_HEAD / SLOT] = FREE_NONE | 0x1234_0000;

        // SAFETY: the Windows structs contain integral fields, pointers and byte arrays.
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        let mut fault: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        ctx.Rax = FREE_NONE | 0xffff_ffff_0000_0000;
        ctx.Rsi = EMPTY_RSI;
        fault.ExceptionCode = EXCEPTION_BREAKPOINT;
        fault.ExceptionAddress = (base + BREAK_RVA + 1) as *mut _;

        // A different image, then a base that does not hold the test.
        assert!(!enable_frame_batch_take("other image", base));
        image[RETEST_RVA] ^= 1;
        assert!(!enable_frame_batch_take(TITLE_HASH, base));
        image[RETEST_RVA] ^= 1;
        assert!(enable_frame_batch_take(TITLE_HASH, base));

        let most = Duration::from_millis(2);

        // A pool with no free context waits, then lets the breakpoint go on,
        // with the thread's last error as the title left it.
        // SAFETY: plain writes and reads of this thread's own value.
        unsafe { SetLastError(0x1234_5678) };
        assert!(!clobbering(|| recover_within(base, &fault, &mut ctx, most)));
        assert_eq!(unsafe { GetLastError() }, 0x1234_5678);
        assert_ne!(ctx.Rip, (base + RETEST_RVA) as u64);

        // A context free from here on, so each of these is refused by its
        // own check and not by the empty pool: another breakpoint, another
        // test's `rax`, another `rsi`.
        pool[FREE_HEAD / SLOT] = 0x1234;
        assert_eq!(pool[FREE_HEAD / SLOT], 0x1234);
        let at = fault.ExceptionAddress;
        fault.ExceptionAddress = (base + BREAK_RVA - 1) as *mut _;
        ctx.Rip = 0;
        assert!(!recover_within(base, &fault, &mut ctx, most));
        fault.ExceptionAddress = at;
        ctx.Rax = 0x1234;
        assert!(!recover_within(base, &fault, &mut ctx, most));
        ctx.Rax = FREE_NONE | 0xffff_ffff_0000_0000;
        ctx.Rsi = 0;
        assert!(!recover_within(base, &fault, &mut ctx, most));
        ctx.Rsi = EMPTY_RSI;
        assert_eq!(ctx.Rip, 0, "a refused breakpoint leaves the context alone");

        // The take goes back to its own test, whether the system reports the
        // breakpoint at the int3 or just past it.
        for at in [BREAK_RVA, BREAK_RVA + 1] {
            fault.ExceptionAddress = (base + at) as *mut _;
            ctx.Rip = 0;
            // SAFETY: plain writes and reads of this thread's own value.
            unsafe { SetLastError(0x8765_4321) };
            assert!(clobbering(|| recover_within(base, &fault, &mut ctx, most)));
            assert_eq!(unsafe { GetLastError() }, 0x8765_4321);
            assert_eq!(ctx.Rip, (base + RETEST_RVA) as u64);
        }

        // A different image disables it again.
        assert!(!enable_frame_batch_take("other image", base));
        assert!(!recover(&fault, &mut ctx));
    }

    #[test]
    fn the_first_takes_are_logged_then_one_in_a_hundred() {
        let logged: Vec<u64> = (1..=300).filter(|&n| said(n)).collect();
        assert_eq!(logged, [1, 2, 3, 4, 5, 6, 7, 8, 100, 200, 300]);
    }
}
