fn largest_l3(l3s: &[(u64, usize)]) -> Option<(u64, usize)> {
    let largest = l3s.iter().copied().max_by_key(|&(bytes, _)| bytes)?;
    let ties = l3s.iter().filter(|&&(bytes, _)| bytes == largest.0).count();
    (l3s.len() >= 2 && ties == 1).then_some(largest)
}

pub fn mask_for_largest_l3(l3s: &[(u64, usize)], process_mask: usize) -> Option<usize> {
    let (_, l3_mask) = largest_l3(l3s)?;
    let target = l3_mask & process_mask;
    (target != 0 && target != process_mask).then_some(target)
}

fn pin_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

fn processor_range(mask: usize) -> String {
    let first = mask.trailing_zeros();
    let last = usize::BITS - 1 - mask.leading_zeros();
    format!("{first}-{last}")
}

#[cfg(windows)]
fn group0_l3(
    record: &windows_sys::Win32::System::SystemInformation::SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
) -> Option<(u64, usize)> {
    let cache = unsafe { &record.Anonymous.Cache };
    if cache.Level != 3 {
        return None;
    }
    let masks = unsafe { std::slice::from_raw_parts(cache.Anonymous.GroupMasks.as_ptr(), cache.GroupCount as usize) };
    let group0 = masks.iter().find(|affinity| affinity.Group == 0)?;
    Some((u64::from(cache.CacheSize), group0.Mask))
}

#[cfg(windows)]
fn read_l3s() -> Vec<(u64, usize)> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationCache, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut length = 0u32;
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut length) };
    if length == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    let base = buffer.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX;
    if unsafe { GetLogicalProcessorInformationEx(RelationCache, base, &mut length) } == 0 {
        return Vec::new();
    }
    let mut l3s = Vec::new();
    let mut offset = 0usize;
    while offset + 8 <= length as usize {
        let record = unsafe { &*((base as *const u8).add(offset) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX) };
        if record.Size == 0 {
            break;
        }
        offset += record.Size as usize;
        l3s.extend(group0_l3(record));
    }
    l3s
}

#[cfg(windows)]
pub fn pin_to_largest_l3() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessAffinityMask};
    if pin_disabled(std::env::var("LARP_L3_PIN").ok().as_deref()) {
        tracing::info!("L3 pin: skipped (LARP_L3_PIN is off)");
        return;
    }
    let l3s = read_l3s();
    let process = crate::host::process_affinity_mask();
    let (Some(target), Some((bytes, _))) = (mask_for_largest_l3(&l3s, process), largest_l3(&l3s)) else { return };
    if unsafe { SetProcessAffinityMask(GetCurrentProcess(), target) } == 0 {
        tracing::warn!("L3 pin: SetProcessAffinityMask failed for {target:#X}");
        return;
    }
    tracing::info!(
        "L3 pin: process pinned to the largest L3 ({} MiB), processors {} (mask {target:#X})",
        bytes >> 20,
        processor_range(target)
    );
}

#[cfg(not(windows))]
pub fn pin_to_largest_l3() {}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const X3D: [(u64, usize); 2] = [(96 * MIB, 0xFFFF), (32 * MIB, 0xFFFF_0000)];

    #[test]
    fn pins_the_larger_l3_when_the_process_spans_both() {
        assert_eq!(mask_for_largest_l3(&X3D, 0xFFFF_FFFF), Some(0xFFFF));
    }

    #[test]
    fn leaves_a_process_already_on_the_larger_l3() {
        assert_eq!(mask_for_largest_l3(&X3D, 0xFFFF), None);
    }

    #[test]
    fn leaves_a_process_pinned_to_the_other_l3() {
        assert_eq!(mask_for_largest_l3(&X3D, 0xFFFF_0000), None);
    }

    #[test]
    fn intersects_a_partial_process_mask() {
        assert_eq!(mask_for_largest_l3(&X3D, 0x00FF_00FF), Some(0x00FF));
    }

    #[test]
    fn leaves_equal_l3s_alone() {
        let equal = [(32 * MIB, 0xFFFF), (32 * MIB, 0xFFFF_0000)];
        assert_eq!(mask_for_largest_l3(&equal, 0xFFFF_FFFF), None);
    }

    #[test]
    fn leaves_a_single_l3_alone() {
        assert_eq!(mask_for_largest_l3(&[(32 * MIB, 0xFFFF)], 0xFFFF_FFFF), None);
        assert_eq!(mask_for_largest_l3(&[], 0xFFFF_FFFF), None);
    }

    #[test]
    fn a_tie_for_largest_with_a_smaller_third_is_not_unique() {
        let tied = [(96 * MIB, 0xFF), (96 * MIB, 0xFF00), (32 * MIB, 0xFF_0000)];
        assert_eq!(mask_for_largest_l3(&tied, 0xFFFF_FFFF), None);
    }

    #[test]
    fn the_pin_opt_out_takes_off_values_only() {
        assert!(!pin_disabled(None));
        assert!(!pin_disabled(Some("")));
        assert!(!pin_disabled(Some("1")));
        assert!(pin_disabled(Some("0")));
        assert!(pin_disabled(Some(" OFF ")));
        assert!(pin_disabled(Some("false")));
        assert!(pin_disabled(Some("No")));
    }

    #[test]
    fn names_the_processor_range_of_a_mask() {
        assert_eq!(processor_range(0xFFFF), "0-15");
        assert_eq!(processor_range(0xFFFF_0000), "16-31");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "reads this machine's L3 layout: a Ryzen 9 9950X3D"]
    fn enumerates_the_real_l3s_of_the_9950x3d() {
        let mut l3s = read_l3s();
        println!("L3s: {:?}", l3s.iter().map(|&(b, m)| (b / MIB, format!("{m:#X}"))).collect::<Vec<_>>());
        l3s.sort();
        assert_eq!(l3s, vec![(32 * MIB, 0xFFFF_0000), (96 * MIB, 0xFFFF)]);
    }
}
