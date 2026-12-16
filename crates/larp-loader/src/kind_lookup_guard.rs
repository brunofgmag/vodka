//! Recovery for an unchecked lookup in the 1.0.2.1 title (#1610, #3042).
//!
//! The virtual getter at `+0x56ed70` returns a one-byte kind for a 16-bit
//! id. It asks three tables in turn; the first two results are checked for
//! null, the third is read unchecked (`mov al,[rax+0xe]`). When no table has
//! the id the title faults reading address `0xe`, on some PCs on every
//! launch while it idles on the title screen (larpcity/larp #2801, #4606).
//!
//! The caller that crashes (`+0x258e252`) passes the kind to the kind table
//! lookup at `+0x55aec90`, which answers null for `0xff`, and on null stores
//! its "none" result (`0x0fffffff`) and leaves. So this guard answers `0xff`,
//! the title's own "no kind", for exactly that fault and resumes at the
//! getter's shared tail (`movzx eax,al`). Every other exception goes on to the
//! ordinary crash diagnostics.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_RECORD, ReadProcessMemory,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const TITLE_HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
/// `mov al,[rax+0xe]` after the third, unchecked lookup.
const FAULT_RVA: usize = 0x56edab;
/// The getter's shared tail: `movzx eax,al`.
const RESUME_RVA: usize = 0x56edae;
/// The field offset the faulting read adds to the null result.
const FIELD: usize = 0xe;
/// The kind the title's kind table answers null for (`+0x55aec90`).
const NO_KIND: u64 = 0xff;
/// Where [`SITE`] starts: the third lookup's argument setup.
const SITE_RVA: usize = 0x56eda1;
/// `mov rcx,rdi; mov edx,esi; call +0x28cd220; mov al,[rax+0xe];
/// movzx eax,al; add rsp,0x28; pop rdi; pop rsi; ret`
const SITE: [u8; 23] = [
    0x48, 0x89, 0xf9, 0x89, 0xf2, 0xe8, 0x75, 0xe4, 0x35, 0x02, 0x8a, 0x40, 0x0e, 0x0f, 0xb6, 0xc0,
    0x48, 0x83, 0xc4, 0x28, 0x5f, 0x5e, 0xc3,
];

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static CAUGHT: AtomicU64 = AtomicU64::new(0);

/// Enables the recovery for one mapped 1.0.2.1 image. Call before running
/// title code, with the original title hash and the mapped base. Returns
/// whether the image matched.
pub fn enable_kind_lookup_guard(hash: &str, base: usize) -> bool {
    let enabled = hash == TITLE_HASH && matches_image(base);
    TITLE_BASE.store(if enabled { base } else { 0 }, Ordering::Relaxed);
    enabled
}

/// How many times the guard answered "no kind" instead of letting the title
/// crash.
#[cfg(test)]
fn kind_lookup_guard_caught() -> u64 {
    CAUGHT.load(Ordering::Relaxed)
}

fn matches_image(base: usize) -> bool {
    base != 0 && base.checked_add(SITE_RVA).and_then(read) == Some(SITE)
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

pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    let base = TITLE_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return false;
    }
    recover_for(base, fault, ctx)
}

fn recover_for(base: usize, fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    if fault.ExceptionCode != EXCEPTION_ACCESS_VIOLATION
        || fault.ExceptionFlags != 0
        || fault.NumberParameters != 2
        // A read of the field of a null result, nothing else.
        || fault.ExceptionInformation[..2] != [0, FIELD]
        || ctx.Rax != 0
        || base.checked_add(FAULT_RVA) != Some(ctx.Rip as usize)
        || fault.ExceptionAddress as usize != ctx.Rip as usize
        || !matches_image(base)
    {
        return false;
    }
    // The tail widens al into the getter's result: "no kind".
    ctx.Rax = NO_KIND;
    ctx.Rip = (base + RESUME_RVA) as u64;
    CAUGHT.fetch_add(1, Ordering::Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_only_the_null_kind_read() {
        let image = SITE.to_vec();
        let base = image.as_ptr() as usize - SITE_RVA;
        assert!(!enable_kind_lookup_guard("other image", base));
        assert!(!enable_kind_lookup_guard(TITLE_HASH, 0));
        assert!(matches_image(base));
        assert_eq!(FAULT_RVA - SITE_RVA + 3, RESUME_RVA - SITE_RVA);
        assert_eq!(
            image[FAULT_RVA - SITE_RVA..][..3],
            [0x8a, 0x40, FIELD as u8]
        );
        assert_eq!(image[RESUME_RVA - SITE_RVA..][..3], [0x0f, 0xb6, 0xc0]);

        // SAFETY: the Windows structs contain integral fields, pointers and byte arrays.
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        let mut fault: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        let at = (base + FAULT_RVA) as u64;
        let reset = |ctx: &mut CONTEXT| {
            ctx.Rip = at;
            ctx.Rax = 0;
        };
        reset(&mut ctx);
        fault.ExceptionCode = EXCEPTION_ACCESS_VIOLATION;
        fault.ExceptionAddress = at as *mut _;
        fault.NumberParameters = 2;
        fault.ExceptionInformation[1] = FIELD;

        // A write, another address, a non-null result, another place: not ours.
        fault.ExceptionInformation[0] = 1;
        assert!(!recover_for(base, &fault, &mut ctx));
        fault.ExceptionInformation[0] = 0;
        fault.ExceptionInformation[1] = FIELD + 1;
        assert!(!recover_for(base, &fault, &mut ctx));
        fault.ExceptionInformation[1] = FIELD;
        ctx.Rax = 0x1000;
        assert!(!recover_for(base, &fault, &mut ctx));
        reset(&mut ctx);
        ctx.Rip += 3;
        assert!(!recover_for(base, &fault, &mut ctx));
        reset(&mut ctx);
        fault.ExceptionFlags = 1;
        assert!(!recover_for(base, &fault, &mut ctx));
        fault.ExceptionFlags = 0;
        fault.ExceptionCode = EXCEPTION_ACCESS_VIOLATION + 1;
        assert!(!recover_for(base, &fault, &mut ctx));
        fault.ExceptionCode = EXCEPTION_ACCESS_VIOLATION;

        // Other bytes at the site (another build, a patch): not ours.
        let mut changed = image.clone();
        changed[5] ^= 1;
        let changed_base = changed.as_ptr() as usize - SITE_RVA;
        let mut changed_ctx = ctx;
        changed_ctx.Rip = (changed_base + FAULT_RVA) as u64;
        let mut changed_fault = fault;
        changed_fault.ExceptionAddress = changed_ctx.Rip as *mut _;
        assert!(!recover_for(changed_base, &changed_fault, &mut changed_ctx));

        let before = kind_lookup_guard_caught();
        assert!(enable_kind_lookup_guard(TITLE_HASH, base));
        assert!(recover(&fault, &mut ctx));
        assert!(!enable_kind_lookup_guard(TITLE_HASH, 0));
        assert!(!recover(&fault, &mut ctx));
        assert_eq!(ctx.Rax, NO_KIND);
        assert_eq!(ctx.Rip, (base + RESUME_RVA) as u64);
        assert_eq!(kind_lookup_guard_caught(), before + 1);
    }
}
