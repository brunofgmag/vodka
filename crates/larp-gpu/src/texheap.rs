//! Host textures for the textures the title places, cut from heaps that
//! stay.
//!
//! A committed texture is an allocation of the graphics kernel's on
//! Microsoft's runtime, and the title places textures by the thousand a
//! second while it streams: a capture of a drive had 171,774 of them in
//! 150 s at 0.31 ms each on the title's render thread, 72% of the time of
//! its long frames. A texture placed in a heap that
//! is there already asks the kernel for nothing.
//!
//! The heaps and their pieces are D3D12 Memory Allocator's (`d3d12ma/`,
//! built by `build.rs`). The shim keeps separate pools by size and use,
//! and takes a piece back when the host destroys the texture placed in it
//! (the piece is the texture's private data).
//!
//! Whether a heap may be made for a texture is the budget's word
//! (`crate::cardmem::may_grow`): while the card's use with one more heap is
//! at or under the target, it may; from there a texture takes free space of
//! the heaps there are, which `crate::mips` holds free by dropping kept
//! textures. A texture that finds no room there has a heap made all the
//! same, counted: it is one the title shows. A texture larger than a heap
//! has a heap of its own, counted.
//!
//! No heap goes back to the driver when its last texture goes. A heap given
//! back that moment was followed, seconds later, by a read of the title's
//! inside the range given back and a device removal; the title on the
//! console cuts its textures from ranges it owns, where a late read of a
//! texture gone finds old data and never faults. Once a frame the empty
//! heaps of all the pools are held under one ceiling in bytes, which
//! `crate::cardmem` sets by the card's room (`crate::cardmem::spare_bytes`),
//! and those past it go back at once, the one empty the longest first
//! ([`keep_empty`]). Kept heaps are counted with the budget's line.
//!
//! A texture that takes 128 KiB or less at the default 64 KiB is placed
//! on 4 KiB instead where the host allows it and it then takes less
//! (`d3d12ma/shim.cpp` `on_4k`): the title streams tens of thousands of
//! textures smaller than 64 KiB, and at the default each takes that. They
//! have heaps of their own, so that their coming and going leaves the
//! larger textures' heaps whole spaces.
//! Counted with the budget's line (`crate::cardmem`).
//!
//! The layer lets a texture go only once the submissions that name
//! it have finished, so a piece is not taken again while the card may use
//! it. A piece holds what the texture before it held: the levels a
//! placement shows are uploaded before they are read
//! (`crate::texevents`).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_STATES, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};
use windows::core::{HRESULT, Interface};

unsafe extern "C" {
    fn larp_d3d12ma_create(device: *mut c_void, adapter: *mut c_void, block: u64, flags: u32, heaps: *mut *mut c_void) -> HRESULT;
    fn larp_d3d12ma_texture(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        state: i32,
        grow: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
        how: *mut u32,
        saved: *mut u64,
    ) -> HRESULT;
    fn larp_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64, spare: *mut u64);
    fn larp_d3d12ma_empty_bytes(heaps: *mut c_void) -> u64;
    fn larp_d3d12ma_oldest_empty_ms(heaps: *mut c_void) -> u64;
    fn larp_d3d12ma_keep_empty(heaps: *mut c_void, max_bytes: u64);
    // LarpCity PR #5691: heap compaction.
    fn larp_d3d12ma_where(heaps: *mut c_void, texture: *mut c_void, heap: *mut u64, taken: *mut u64, size: *mut u64);
    fn larp_d3d12ma_sparse(heaps: *mut c_void, most: u64, sparse: *mut u64, cap: u64, count: *mut u64, free: *mut u64);
    fn larp_d3d12ma_relocate(
        heaps: *mut c_void,
        device: *mut c_void,
        old: *mut c_void,
        state: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
    ) -> HRESULT;
    #[cfg(test)]
    fn larp_d3d12ma_info_key_equal(a: *const D3D12_RESOURCE_DESC, b: *const D3D12_RESOURCE_DESC) -> i32;
}

/// `larp_d3d12ma_create`'s flags (`d3d12ma/shim.cpp`).
const INFO_CACHE: u32 = 1;
const NARROW_SEARCH: u32 = 2;

/// Whether the device's answers for a description are kept, and a
/// texture's bytes taken from its placing.
fn info_cache() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_TEXTURE_ALLOC_INFO_CACHE", "placed textures' allocation info asked once")
}

/// Whether the allocator's search of a heap looks only where a texture could fit.
fn narrow_search() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_TEXHEAP_FAST_SEARCH", "placed textures' heap search narrowed")
}

fn allocator_flags() -> u32 {
    u32::from(info_cache()) * INFO_CACHE | u32::from(narrow_search()) * NARROW_SEARCH
}

// Larger blocks amortize driver heap creation, but each size pool can
// retain an empty block and compaction waits for three top blocks of slack.
// The choice lasts for the run. Allow for a 10-12 GiB launch budget falling
// below 10 GiB while streaming (#871), even with ample room at startup.
pub(crate) const BLOCK: u64 = 64 << 20;
const BLOCK_COMPACT: u64 = 32 << 20;
const BLOCK_STREAMING: u64 = 128 << 20;

fn select_block_size(override_mb: Option<&str>, figures: Option<crate::cardmem::Figures>) -> u64 {
    if let Some(raw) = override_mb
        && let Ok(mb) = raw.trim().parse::<u64>()
        && (8..=256).contains(&mb)
    {
        return mb << 20;
    }
    match figures {
        Some(f) if f.budget < 10 << 30 || f.target().saturating_sub(f.used) < 4 << 30 => {
            BLOCK_COMPACT
        }
        Some(f) if f.budget > 12 << 30 => BLOCK_STREAMING,
        _ => BLOCK,
    }
}

/// The heap size of the pools now: the allocator's base block
/// (`Allocator::block`), or the default before the first texture.
/// (`crate::mips` `compact` sizes the stranded space by it.)
pub(crate) fn block() -> u64 {
    ALLOCATOR.get().and_then(|a| a.as_ref()).map_or(BLOCK, |a| a.block)
}

/// The allocator and its pools (the shim's `Heaps`), kept for the run.
struct Allocator {
    raw: *mut c_void,
    block: u64,
}
// SAFETY: D3D12 Memory Allocator's allocator is made for use from any
// thread (its own locks).
unsafe impl Send for Allocator {}
// SAFETY: as above.
unsafe impl Sync for Allocator {}

static ALLOCATOR: OnceLock<Option<Allocator>> = OnceLock::new();

/// The most bytes of empty heaps a look found since the last line
/// ([`empty_bytes`], [`empty_since_line`]).
static EMPTY_MOST: AtomicU64 = AtomicU64::new(0);
/// The ceiling last said to [`keep_empty`].
static EMPTY_CEILING: AtomicU64 = AtomicU64::new(0);

fn allocator(host: &crate::host::Host) -> Option<&'static Allocator> {
    if let Some(a) = ALLOCATOR.get() {
        return a.as_ref();
    }
    // Query budget before entering `OnceLock::get_or_init` to avoid any re-entrancy
    // through `cardmem::look() -> texheap::bytes()`.
    let override_mb = std::env::var("LARP_TEX_BLOCK_MB").ok();
    let block = select_block_size(override_mb.as_deref(), crate::cardmem::figures());
    ALLOCATOR
        .get_or_init(|| {
            // SAFETY: plain queries and object creation; the allocator
            // holds the device and the adapter it is given.
            let made = unsafe {
                (|| -> windows::core::Result<Allocator> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?
                        .EnumAdapterByLuid(host.device.GetAdapterLuid())?;
                    let mut allocator = std::ptr::null_mut();
                    larp_d3d12ma_create(host.device.as_raw(), adapter.as_raw(), block, allocator_flags(), &mut allocator).ok()?;
                    Ok(Allocator { raw: allocator, block })
                })()
            };
            match made {
                Ok(allocator) => {
                    tracing::info!(
                        "placed textures: host textures cut from D3D12 Memory Allocator's size-segregated pools \
                         (top block {} MiB)",
                        block >> 20
                    );
                    Some(allocator)
                }
                Err(e) => {
                    tracing::error!(error = %e, "placed textures: no allocator for their host textures: none is made");
                    None
                }
            }
        })
        .as_ref()
}

/// A host texture of `desc` (the host's layout) in `state`, placed in a
/// piece of a heap of the allocator's (module comment: whether one may be
/// made for it). `None`, said once, if the allocator or the host refuses
/// it.
#[track_caller]
pub(crate) fn texture(
    host: &crate::host::Host,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<(ID3D12Resource, u64)> {
    let allocator = allocator(host)?;
    let mut texture = std::ptr::null_mut();
    let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
    let grow = crate::cardmem::may_grow(allocator.block);
    // SAFETY: the allocator and the device are live; `desc` is a whole
    // description the caller holds; the out pointers are ours.
    let made = unsafe {
        larp_d3d12ma_texture(
            allocator.raw,
            host.device.as_raw(),
            desc,
            state.0,
            grow.into(),
            &mut texture,
            &mut bytes,
            &mut how,
            &mut saved,
        )
    };
    if made.is_err() || texture.is_null() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                error = %windows::core::Error::from(made),
                bytes,
                "placed textures: a host texture could not be placed in a heap: none is made (said once)"
            );
        });
        return None;
    }
    match how & 3 {
        1 => crate::cardmem::add(crate::cardmem::PAST_TARGET, 1),
        2 => crate::cardmem::add(crate::cardmem::OWN_HEAP, 1),
        _ => {}
    }
    crate::cardmem::add(crate::cardmem::PLACED, 1);
    if how & 4 != 0 {
        crate::cardmem::add(crate::cardmem::PLACED_SMALL, 1);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL_SAVED, saved);
    }
    crate::made::at("texture placed in a heap", bytes);
    // SAFETY: a reference the call gave us.
    Some((unsafe { ID3D12Resource::from_raw(texture) }, bytes))
}

/// The bytes of the heaps on the card and, of them, those in pieces taken
/// (the allocator's own counts); `None` before the first texture. A piece
/// given back is free space of its heap, for the next texture: the heap
/// itself goes back to the system only when it is empty and past the
/// ceiling of [`keep_empty`], so letting textures go lowers the second
/// figure and, as a rule, not the card's memory in use.
pub(crate) fn bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_bytes(allocator.raw, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// The heap `texture` was placed in, as a number (never 0); `None` for a
/// texture with a heap of its own, or one not placed here.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn heap_of(texture: &ID3D12Resource) -> Option<u64> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heap, mut taken, mut size) = (0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run, the texture is the caller's
    // live reference; the out pointers are ours.
    unsafe { larp_d3d12ma_where(allocator.raw, texture.as_raw(), &mut heap, &mut taken, &mut size) };
    (heap != 0).then_some(heap)
}

/// The heaps of the pools for textures that are no targets that hold at
/// most `most_milli` thousandths of their size, those that hold least first
/// (at most `cap`), and the free bytes of the other heaps of those pools.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn sparse(most_milli: u64, cap: usize) -> Option<(Vec<u64>, u64)> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let mut heaps = vec![0u64; cap];
    let (mut count, mut free) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; `heaps` has room for `cap`
    // numbers; the out pointers are ours.
    unsafe { larp_d3d12ma_sparse(allocator.raw, most_milli, heaps.as_mut_ptr(), cap as u64, &mut count, &mut free) };
    heaps.truncate(count as usize);
    Some((heaps, free))
}

/// A texture like `old` (its description, in the copy-destination state),
/// placed in the free space of a heap that holds more than `old`'s heap: no
/// heap is made for it. `None` where there is no such room, or `old` was not
/// placed in a pool's heap. `old` is left as it is: the caller copies it into
/// the new texture and lets it go, and its heap empties with the last.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn relocate(host: &crate::host::Host, old: &ID3D12Resource) -> Option<(ID3D12Resource, u64)> {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COPY_DEST;
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let mut texture = std::ptr::null_mut();
    let mut bytes = 0u64;
    // SAFETY: the allocator, the device and `old` are live; the out pointers
    // are ours.
    let made = unsafe {
        larp_d3d12ma_relocate(
            allocator.raw,
            host.device.as_raw(),
            old.as_raw(),
            D3D12_RESOURCE_STATE_COPY_DEST.0,
            &mut texture,
            &mut bytes,
        )
    };
    if made.is_err() || texture.is_null() {
        return None;
    }
    crate::made::at("texture moved to a fuller heap", bytes);
    // SAFETY: a reference the call gave us.
    Some((unsafe { ID3D12Resource::from_raw(texture) }, bytes))
}

/// Whether the pools' heaps hold enough free space for their textures to be
/// moved together ([`sparse`], `crate::mips` `compact`): `heaps` bytes of
/// heaps, `taken` of them in pieces. Past [`COMPACT_SLACK_BLOCKS`] heaps'
/// worth and a quarter of the heaps, the free space is stranded in heaps
/// that hold a few textures each. With the card past its target
/// (`card_over`), the quarter is not waited for: the streaming pressure
/// thins textures then.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn compaction_wanted(heaps: u64, taken: u64, block: u64, card_over: bool) -> bool {
    let free = heaps.saturating_sub(taken);
    block != 0 && free >= block * COMPACT_SLACK_BLOCKS && (card_over || free * 4 >= heaps)
}

/// [`compaction_wanted`]'s free space, in heaps. (LarpCity PR #5691.)
const COMPACT_SLACK_BLOCKS: u64 = 3;

/// The pools' heaps, their count and bytes, the bytes of all the
/// allocator's heaps (the rest are heaps of one texture), and how many of
/// the pools' heaps are empty and kept; `None` before the first texture. A
/// pass over the heaps: for a line, not a frame.
pub(crate) fn blocks() -> Option<[u64; 4]> {
    block_usage().map(|[count, pooled, all, _, spare]| [count, pooled, all, spare])
}

/// Same pass, including allocated bytes for compaction.
pub(crate) fn block_usage() -> Option<[u64; 5]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut count, mut pooled, mut spare, mut all, mut taken) = (0u64, 0u64, 0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe {
        larp_d3d12ma_blocks(allocator.raw, &mut count, &mut pooled, &mut spare);
        larp_d3d12ma_bytes(allocator.raw, &mut all, &mut taken);
    }
    Some([count, pooled, all, taken, spare])
}

/// The bytes of the pools' empty heaps together, 0 before the first
/// texture. A count the pools keep as heaps empty and fill, not a pass over
/// the heaps: said once a frame.
pub(crate) fn empty_bytes() -> u64 {
    let Some(allocator) = ALLOCATOR.get().and_then(Option::as_ref) else {
        return 0;
    };
    // SAFETY: the allocator is live for the run.
    let empty = unsafe { larp_d3d12ma_empty_bytes(allocator.raw) };
    EMPTY_MOST.fetch_max(empty, Ordering::Relaxed);
    empty
}

/// Gives the pools' empty heaps back to the driver until they hold `most`
/// bytes or fewer together, the heap empty the longest first, whichever
/// pool holds it. The ceiling is `crate::cardmem::spare_bytes`'s, said once
/// a frame. The late reads that removed the device came 5.0 s and 5.4 s
/// after the texture went, so the heaps kept are the ones emptied last.
pub(crate) fn keep_empty(most: u64) {
    EMPTY_CEILING.store(most, Ordering::Relaxed);
    let Some(allocator) = ALLOCATOR.get().and_then(Option::as_ref) else {
        return;
    };
    // SAFETY: the allocator is live for the run.
    unsafe { larp_d3d12ma_keep_empty(allocator.raw, most) };
}

/// For the budget's line: the most bytes of empty heaps a look found since
/// the last line, the ceiling said last, and how long the heap empty the
/// longest has been empty, in ms; `None` before the first texture. A pass
/// over the heaps: for a line, not a frame.
pub(crate) fn empty_since_line() -> Option<[u64; 3]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    // SAFETY: the allocator is live for the run.
    let oldest = unsafe { larp_d3d12ma_oldest_empty_ms(allocator.raw) };
    Some([
        EMPTY_MOST.swap(0, Ordering::Relaxed),
        EMPTY_CEILING.load(Ordering::Relaxed),
        oldest,
    ])
}

#[cfg(test)]
mod empty_tests {
    use std::time::Duration;

    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON,
        D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12CreateDevice, ID3D12Device,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

    const TEST_BLOCK: u64 = 8 << 20;

    /// A 1024 by 1024 RGBA texture with `flags`: 4 MB placed, two to a heap
    /// of [`TEST_BLOCK`]. A target goes to the targets' pool, apart from the
    /// others.
    fn texture_of_four_megabytes(flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 1024,
            Height: 1024,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        }
    }

    /// A texture of `desc` placed in a heap of the allocator's, which may
    /// make one.
    ///
    /// # Safety
    /// `allocator` is the shim's live `Heaps` over `device`.
    unsafe fn place_texture(
        allocator: *mut c_void,
        device: &ID3D12Device,
        desc: &D3D12_RESOURCE_DESC,
    ) -> ID3D12Resource {
        let mut texture = std::ptr::null_mut();
        let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
        // SAFETY: the caller's word; the out pointers are ours.
        unsafe {
            larp_d3d12ma_texture(
                allocator,
                device.as_raw(),
                desc,
                D3D12_RESOURCE_STATE_COMMON.0,
                1,
                &mut texture,
                &mut bytes,
                &mut how,
                &mut saved,
            )
            .ok()
            .unwrap();
            assert_eq!(bytes, 4 << 20);
            ID3D12Resource::from_raw(texture)
        }
    }

    /// The pools' heaps and, of them, the empty ones.
    fn heaps_and_empty(allocator: *mut c_void) -> [u64; 2] {
        let (mut count, mut bytes, mut spare) = (0u64, 0u64, 0u64);
        // SAFETY: the allocator is live; the out pointers are ours.
        unsafe { larp_d3d12ma_blocks(allocator, &mut count, &mut bytes, &mut spare) };
        [count, spare]
    }

    /// How long the heap empty the longest has been empty, in ms.
    fn oldest_empty_ms(allocator: *mut c_void) -> u64 {
        // SAFETY: the allocator is live.
        unsafe { larp_d3d12ma_oldest_empty_ms(allocator) }
    }

    /// Gives back empty heaps down to `most` bytes of them.
    fn keep_empty_in(allocator: *mut c_void, most: u64) {
        // SAFETY: the allocator is live.
        unsafe { larp_d3d12ma_keep_empty(allocator, most) };
    }

    /// A device on the default adapter and the allocator over it, with
    /// heaps of [`TEST_BLOCK`].
    fn device_and_allocator() -> (ID3D12Device, *mut c_void) {
        // SAFETY: plain creation on the default adapter, and the allocator
        // over that device and its adapter; the out pointers are ours and
        // outlive the calls.
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
            let device = device.unwrap();
            let adapter: IDXGIAdapter =
                CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                    .unwrap()
                    .EnumAdapterByLuid(device.GetAdapterLuid())
                    .unwrap();
            let mut allocator = std::ptr::null_mut();
            larp_d3d12ma_create(
                device.as_raw(),
                adapter.as_raw(),
                TEST_BLOCK,
                0,
                &mut allocator,
            )
            .ok()
            .unwrap();
            (device, allocator)
        }
    }

    /// The allocator on a real device: no heap goes back as it empties, and
    /// a ceiling gives back the heaps empty the longest first, down to it.
    #[test]
    #[ignore = "requires a hardware D3D12 adapter"]
    fn the_heaps_empty_the_longest_go_first_down_to_the_ceiling() {
        let (device, allocator) = device_and_allocator();
        let desc = texture_of_four_megabytes(D3D12_RESOURCE_FLAG_NONE);
        let mut textures: Vec<ID3D12Resource> = (0..6)
            // SAFETY: the allocator is live over `device`.
            .map(|_| unsafe { place_texture(allocator, &device, &desc) })
            .collect();
        assert_eq!(
            heaps_and_empty(allocator),
            [3, 0],
            "six textures of 4 MB in heaps of 8 MB"
        );

        for _ in 0..3 {
            drop(textures.drain(..2));
            std::thread::sleep(Duration::from_millis(300));
        }
        assert_eq!(
            heaps_and_empty(allocator),
            [3, 3],
            "no heap is given back as it empties"
        );
        // SAFETY: the allocator is live.
        assert_eq!(
            unsafe { larp_d3d12ma_empty_bytes(allocator) },
            3 * TEST_BLOCK
        );

        let first = oldest_empty_ms(allocator);
        keep_empty_in(allocator, 3 * TEST_BLOCK);
        assert_eq!(
            heaps_and_empty(allocator),
            [3, 3],
            "at the ceiling, none goes"
        );

        keep_empty_in(allocator, 2 * TEST_BLOCK + TEST_BLOCK / 2);
        let second = oldest_empty_ms(allocator);
        assert_eq!(
            heaps_and_empty(allocator),
            [2, 2],
            "one heap past the ceiling goes"
        );
        assert!(
            second + 200 <= first,
            "the heap emptied first went: the oldest was empty for {first} ms and is now {second} ms"
        );

        keep_empty_in(allocator, TEST_BLOCK);
        let third = oldest_empty_ms(allocator);
        assert_eq!(heaps_and_empty(allocator), [1, 1]);
        assert!(
            third + 200 <= second,
            "the heap emptied second went: {second} ms then {third} ms"
        );

        keep_empty_in(allocator, 0);
        assert_eq!(
            heaps_and_empty(allocator),
            [0, 0],
            "with no ceiling, all go"
        );
        assert_eq!(oldest_empty_ms(allocator), 0);
    }

    /// The ceiling is over the pools together: a heap empty in one pool and
    /// one in another make two heaps against it, and the one empty the
    /// longest goes whichever pool holds it.
    #[test]
    #[ignore = "requires a hardware D3D12 adapter"]
    fn the_ceiling_holds_the_empty_heaps_of_all_the_pools_together() {
        let (device, allocator) = device_and_allocator();
        let target = texture_of_four_megabytes(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        let plain = texture_of_four_megabytes(D3D12_RESOURCE_FLAG_NONE);
        // SAFETY: the allocator is live over `device`.
        let (in_targets, in_plain) = unsafe {
            (
                place_texture(allocator, &device, &target),
                place_texture(allocator, &device, &plain),
            )
        };
        assert_eq!(heaps_and_empty(allocator), [2, 0], "a heap in each pool");

        drop(in_targets);
        std::thread::sleep(Duration::from_millis(300));
        drop(in_plain);
        assert_eq!(heaps_and_empty(allocator), [2, 2]);

        keep_empty_in(allocator, TEST_BLOCK);
        assert_eq!(
            heaps_and_empty(allocator),
            [1, 1],
            "one empty heap for the pools together, not one for each"
        );
        assert!(
            oldest_empty_ms(allocator) < 200,
            "the heap kept is the one emptied last"
        );

        // SAFETY: as above.
        let again = unsafe { place_texture(allocator, &device, &target) };
        assert_eq!(
            heaps_and_empty(allocator),
            [2, 1],
            "a target makes a heap again: the targets' pool kept none"
        );
        drop(again);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache's key holds every field of a description: two that differ
    /// in any one are two keys.
    #[cfg(windows)]
    #[test]
    fn every_field_of_a_description_is_in_its_key() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        let base = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 512,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 10,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let equal = |a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC| {
            // SAFETY: two whole descriptions.
            unsafe { larp_d3d12ma_info_key_equal(a, b) == 1 }
        };
        assert!(equal(&base, &base.clone()));
        let changes: [fn(&mut D3D12_RESOURCE_DESC); 11] = [
            |d| d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            |d| d.Alignment = 4096,
            |d| d.Width = 1024,
            |d| d.Height = 512,
            |d| d.DepthOrArraySize = 6,
            |d| d.MipLevels = 9,
            |d| d.Format = DXGI_FORMAT_R8G8B8A8_UNORM,
            |d| d.SampleDesc.Count = 4,
            |d| d.SampleDesc.Quality = 1,
            |d| d.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
            |d| d.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut other = base;
            change(&mut other);
            assert!(!equal(&base, &other), "field {i}");
        }
    }

    // LarpCity PR #5691: heap compaction.
    #[test]
    fn compaction_waits_for_stranded_space() {
        const B: u64 = 32 << 20;
        // Full heaps, or one heap's worth free: nothing to gain.
        assert!(!super::compaction_wanted(20 * B, 20 * B, B, false));
        assert!(!super::compaction_wanted(20 * B, 19 * B, B, false));
        // A drive on a 6 GB card: 37 heaps holding 16 heaps' worth.
        assert!(super::compaction_wanted(37 * B, 16 * B, B, false));
        // Three heaps free of forty: under a quarter.
        assert!(!super::compaction_wanted(40 * B, 37 * B, B, false));
        // No heaps, or an allocator not made.
        assert!(!super::compaction_wanted(0, 0, B, false));
        assert!(!super::compaction_wanted(10 * B, 0, 0, false));
    }

    // LarpCity PR #5691: heap compaction.
    #[test]
    fn past_the_cards_target_the_slack_alone_decides() {
        const B: u64 = 32 << 20;
        // 31 heaps with 182 MB free: under a quarter, taken only when the card is over.
        let (heaps, taken) = (31 * B, 31 * B - (182 << 20));
        assert!(!super::compaction_wanted(heaps, taken, B, false));
        assert!(super::compaction_wanted(heaps, taken, B, true));
        // The allocator's own slack is never moved for.
        assert!(!super::compaction_wanted(40 * B, 38 * B, B, true));
        assert!(!super::compaction_wanted(10 * B, 0, 0, true));
    }

    unsafe extern "C" {
        fn larp_d3d12ma_fail_growths(count: i32);
    }

    /// The shim's counts of its heaps grow a map and a list, which throw where
    /// memory is short: the shim answers a failure and gives the allocator's
    /// piece back, and nothing is thrown across to Rust (which would end the
    /// process). On WARP, which every Windows has.
    /// (LarpCity PR #5691.)
    #[test]
    fn a_failed_growth_of_the_shims_counts_is_an_answer_and_gives_the_piece_back() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::CreateDXGIFactory1;
        // SAFETY: plain DXGI and D3D12 calls; the shim's on a device and
        // allocator made here, with pointers to live locals.
        unsafe {
            let Ok(adapter) = CreateDXGIFactory1::<IDXGIFactory4>().and_then(|f| f.EnumWarpAdapter::<IDXGIAdapter>()) else {
                eprintln!("no WARP adapter: skipped");
                return;
            };
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                eprintln!("no WARP device: skipped");
                return;
            }
            let device = device.expect("device");
            let mut heaps = std::ptr::null_mut();
            larp_d3d12ma_create(device.as_raw(), adapter.as_raw(), BLOCK_COMPACT, allocator_flags(), &mut heaps).ok().expect("allocator");
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 64,
                Height: 64,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let place = |texture: &mut *mut c_void| {
                let (mut bytes, mut how, mut saved) = (0, 0, 0);
                larp_d3d12ma_texture(heaps, device.as_raw(), &desc, D3D12_RESOURCE_STATE_COMMON.0, 1, texture, &mut bytes, &mut how, &mut saved)
            };
            let taken = || {
                let (mut all, mut taken) = (0, 0);
                larp_d3d12ma_bytes(heaps, &mut all, &mut taken);
                taken
            };

            // Both tries (on 4 KiB, then at the default alignment) fail to count their piece.
            larp_d3d12ma_fail_growths(2);
            let mut texture = std::ptr::null_mut();
            assert_eq!(place(&mut texture), E_OUTOFMEMORY);
            assert!(texture.is_null());
            assert_eq!(taken(), 0, "the allocator's piece is given back");

            // And the shim works on: no lock is left taken, nothing is counted twice.
            larp_d3d12ma_fail_growths(0);
            place(&mut texture).ok().expect("placed once memory is there");
            let texture = ID3D12Resource::from_raw(texture);
            assert!(taken() > 0);

            // The sparse heaps' list cannot grow: none is found, nothing is free.
            let (mut sparse, mut count, mut free) = ([0u64; 4], 7, 7);
            larp_d3d12ma_fail_growths(1);
            larp_d3d12ma_sparse(heaps, 1000, sparse.as_mut_ptr(), 4, &mut count, &mut free);
            assert_eq!((count, free), (0, 0));
            larp_d3d12ma_sparse(heaps, 1000, sparse.as_mut_ptr(), 4, &mut count, &mut free);
            assert_eq!(count, 1, "the heap the texture is in, once the list can grow");

            drop(texture);
            assert_eq!(taken(), 0);
        }
    }

    #[test]
    fn streaming_blocks_require_budget_and_headroom() {
        const GIB: u64 = 1 << 30;
        let card = |budget, used| Some(crate::cardmem::Figures { budget, used, system: 16 * GIB });
        assert_eq!(select_block_size(None, None), BLOCK);
        assert_eq!(select_block_size(None, card(7 * GIB, GIB)), BLOCK_COMPACT);
        assert_eq!(select_block_size(None, card(10 * GIB - 1, 0)), BLOCK_COMPACT);
        assert_eq!(select_block_size(None, card(10 * GIB, 0)), BLOCK);
        assert_eq!(select_block_size(None, card(12 * GIB, 0)), BLOCK);
        assert_eq!(select_block_size(None, card(12 * GIB + 1, 0)), BLOCK_STREAMING);
        for (budget, expected) in [(11 * GIB, BLOCK), (16 * GIB, BLOCK_STREAMING)] {
            let used = card(budget, 0).unwrap().target() - 4 * GIB;
            assert_eq!(select_block_size(None, card(budget, used)), expected);
            assert_eq!(select_block_size(None, card(budget, used + 1)), BLOCK_COMPACT);
            assert_eq!(select_block_size(None, card(budget, budget + 1)), BLOCK_COMPACT);
        }
    }

    #[test]
    fn launch_block_allows_compaction_after_a_budget_drop() {
        // #871: the budget fell to 9864 MiB with 10195 MiB in use. The
        // original 128 MiB blocks left 375 MiB just below the slack gate.
        let launch = crate::cardmem::Figures {
            budget: 11175 << 20,
            system: 11175 << 20,
            used: 1295 << 20,
        };
        let block = select_block_size(None, Some(launch));
        assert_eq!(block, BLOCK);
        assert!(compaction_wanted(1408 << 20, 1033 << 20, block, true));
        assert!(!compaction_wanted(1408 << 20, 1033 << 20, BLOCK_STREAMING, true));
    }

    #[test]
    fn explicit_block_size_takes_precedence_over_budget() {
        let small = Some(crate::cardmem::Figures { budget: 5 << 30, used: 0, system: 16 << 30 });
        let roomy = Some(crate::cardmem::Figures { budget: 16 << 30, used: 0, system: 16 << 30 });
        assert_eq!(select_block_size(Some(" 8 "), roomy), 8 << 20);
        assert_eq!(select_block_size(Some("256"), small), 256 << 20);
        assert_eq!(select_block_size(Some("128"), None), BLOCK_STREAMING);
        assert_eq!(select_block_size(Some("auto"), None), BLOCK);
        assert_eq!(select_block_size(Some("7"), small), BLOCK_COMPACT);
        assert_eq!(select_block_size(Some("257"), roomy), BLOCK_STREAMING);
    }
}
