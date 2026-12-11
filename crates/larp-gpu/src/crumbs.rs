//! Breadcrumbs for a device removal (`LARP_CRUMBS`): where on each host queue the card was when it
//! stopped.
//!
//! The places are the card zones' marks ([`crate::cardzones::mark`]): each change of compute
//! program, of a draw's pipeline, or to work of the layer's own. Each mark gets a number. The list
//! writes it into memory the CPU reads, with `WriteBufferImmediate`: once as the work after the
//! mark starts (`MARKER_IN`), and with `2` also the number of the mark before once the work before
//! it has ended (`MARKER_OUT`). Where the card has `VK_AMD_buffer_marker`, vkd3d-proton turns both
//! into `vkCmdWriteBufferMarkerAMD`. NVIDIA's cards don't have it, so vkd3d-proton writes the
//! numbers with `vkCmdUpdateBuffer` and treats each write as a copy into memory that may overlap
//! any other resource. Each write then comes with a barrier, and the card waits at every mark. On
//! an RTX 4080 under Proton the marks took about 5 ms a frame (22.0 against 19.8 frames a second,
//! 2026-12-11), with draws marked by pipeline or only by their targets alike. vkd3d-proton's own
//! breadcrumbs (`VKD3D_CONFIG=breadcrumbs`) use NVIDIA's checkpoints
//! (`VK_NV_device_diagnostic_checkpoints`) there instead, but only in builds with tracing on, and
//! Proton's release builds have it off. The second write also waits for the work before it to end,
//! and so may run apart what would have run together: `1` leaves it out. At a removal the log says,
//! for each queue, the last work that started (and with `2` the last that ended), with the marks of
//! the same list around them.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{HostList, host};

/// Marks remembered by number, for the report.
const RING: usize = 1 << 18;
/// Marks of the same list said around each one the card was at.
const AROUND: u32 = 6;

fn level() -> u32 {
    static LEVEL: OnceLock<u32> = OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("LARP_CRUMBS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

pub(crate) fn on() -> bool {
    level() >= 1
}

struct Crumbs {
    gpu: u64,
    data: *mut u32,
    /// By number modulo [`RING`]: the number, then what the mark was for.
    marks: Vec<AtomicU64>,
    keys: Vec<AtomicU64>,
    /// By number modulo [`RING`]: the list it was recorded into.
    lists: Vec<AtomicUsize>,
    names: RwLock<HashMap<u64, String>>,
}

// SAFETY: the mapping lives as long as the process; the card writes it and the CPU only reads.
unsafe impl Send for Crumbs {}
// SAFETY: as above.
unsafe impl Sync for Crumbs {}

static CRUMBS: OnceLock<Option<Crumbs>> = OnceLock::new();
static NEXT: AtomicU32 = AtomicU32::new(1);

fn crumbs() -> Option<&'static Crumbs> {
    if !on() {
        return None;
    }
    CRUMBS.get_or_init(make).as_ref()
}

fn make() -> Option<Crumbs> {
    let (buffer, data) = host()?.shared_buffer(crate::hostmem::Pool::Diagnostics, 256)?;
    // SAFETY: the mapping of a buffer of 256 bytes.
    unsafe { std::ptr::write_bytes(data, 0, 256) };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    std::mem::forget(buffer);
    tracing::warn!(
        level = level(),
        "breadcrumbs on (LARP_CRUMBS): every card zone of a host list writes where the card is"
    );
    Some(Crumbs {
        gpu,
        data: data.cast(),
        marks: (0..RING).map(|_| AtomicU64::new(0)).collect(),
        keys: (0..RING).map(|_| AtomicU64::new(0)).collect(),
        lists: (0..RING).map(|_| AtomicUsize::new(0)).collect(),
        names: RwLock::new(HashMap::new()),
    })
}

fn queue(list: &HostList) -> u64 {
    // SAFETY: a live list.
    match unsafe { list.list.GetType() } {
        D3D12_COMMAND_LIST_TYPE_COMPUTE => 1,
        _ => 0,
    }
}

fn write(list: &HostList, c: &Crumbs, started: u32, ended: u32) {
    let at = c.gpu + 16 * queue(list);
    let mut params = Vec::with_capacity(2);
    let mut modes = Vec::with_capacity(2);
    if started != 0 {
        params.push(D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: at, Value: started });
        modes.push(D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN);
    }
    if ended != 0 && level() >= 2 {
        params.push(D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: at + 4, Value: ended });
        modes.push(D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
    }
    if params.is_empty() {
        return;
    }
    // SAFETY: an open list; the buffer lives as long as the process.
    unsafe { list.list7.WriteBufferImmediate(params.len() as u32, params.as_ptr(), Some(modes.as_ptr())) };
}

/// Before work of kind `key` is recorded into `list`, whose last mark was `last` (0: none since
/// its reset): a new mark, named by `name` the first time its kind is seen. Returns its number.
pub(crate) fn mark(list: &HostList, key: u64, last: u32, name: impl FnOnce() -> Cow<'static, str>) -> u32 {
    let Some(c) = crumbs() else { return 0 };
    let id = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
    let slot = id as usize % RING;
    c.marks[slot].store(u64::from(id), Ordering::Relaxed);
    c.keys[slot].store(key, Ordering::Relaxed);
    c.lists[slot].store(std::ptr::from_ref(list) as usize, Ordering::Relaxed);
    let known = c.names.read().unwrap_or_else(|e| e.into_inner()).contains_key(&key);
    if !known {
        let name = name().into_owned();
        c.names.write().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(name);
    }
    write(list, c, id, last);
    id
}

/// At the close of `list`, whose last mark was `last`: that it ended.
pub(crate) fn close(list: &HostList, last: u32) {
    let Some(c) = crumbs() else { return };
    write(list, c, 0, last);
}

fn read(c: &Crumbs, dword: u64) -> u32 {
    // SAFETY: a dword of the mapping, written by the card.
    unsafe { std::ptr::read_volatile(c.data.add(dword as usize)) }
}

fn mark_line(c: &Crumbs, names: &HashMap<u64, String>, id: u32) -> Option<(usize, String)> {
    let slot = id as usize % RING;
    if c.marks[slot].load(Ordering::Relaxed) != u64::from(id) {
        return None;
    }
    let key = c.keys[slot].load(Ordering::Relaxed);
    let list = c.lists[slot].load(Ordering::Relaxed);
    let name = names.get(&key).map_or("?", String::as_str);
    Some((list, format!("mark #{id} of list {list:#x}: {name}")))
}

/// At a device removal: for each host queue, the last work that started and the last that
/// ended, with the marks of the same list around them.
pub(crate) fn removal() {
    let Some(c) = crumbs() else { return };
    let names = match c.names.try_read() {
        Ok(n) => n,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            tracing::error!("breadcrumbs at the removal: the names were held by another thread");
            return;
        }
    };
    let newest = NEXT.load(Ordering::Relaxed).saturating_sub(1);
    for (q, queue) in ["graphics", "compute"].iter().enumerate() {
        let started = read(c, 4 * q as u64);
        let ended = read(c, 4 * q as u64 + 1);
        tracing::error!(
            "breadcrumbs at the removal, {queue} queue: last started #{started}, last ended #{ended} (marks made up to #{newest})"
        );
        for (what, id) in [("started", started), ("ended", ended)] {
            if id == 0 {
                continue;
            }
            let Some((list, line)) = mark_line(c, &names, id) else {
                tracing::error!("breadcrumbs: the last {what} on the {queue} queue, #{id}, is no longer remembered");
                continue;
            };
            tracing::error!("breadcrumbs: the last {what} on the {queue} queue: {line}");
            let mut around = Vec::new();
            let mut n = id;
            while around.len() < AROUND as usize && n > 1 && id - n < 4096 {
                n -= 1;
                if let Some((l, line)) = mark_line(c, &names, n)
                    && l == list
                {
                    around.push(line);
                }
            }
            around.reverse();
            let mut n = id;
            let mut after = 0;
            while after < AROUND && n < newest && n - id < 4096 {
                n += 1;
                if let Some((l, line)) = mark_line(c, &names, n)
                    && l == list
                {
                    around.push(format!("{line} (after)"));
                    after += 1;
                }
            }
            for line in around {
                tracing::error!("breadcrumbs:   same list, {line}");
            }
        }
    }
}
