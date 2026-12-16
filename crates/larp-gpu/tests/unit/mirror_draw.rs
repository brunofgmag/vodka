use super::*;

#[test]
fn only_explicit_null_weights_select_current_light() {
    let mut state = State::default();
    let mut table = [0u64; 32];
    let base = table.as_mut_ptr() as u64;
    let weights = base + 6 * 32;
    let write = |dst: u64, at: u32, bytes: u32| {
        crate::descriptor::create_cbv(std::ptr::null_mut(), &[at, 0, bytes, 0], dst);
    };
    assert!(!state.null_mirror_weights());
    state.set_table(false, 1, base);
    assert!(!state.null_mirror_weights()); // no descriptor

    // Neither a null neighbour nor a non-null, short CBV is the reported case.
    write(weights - 32, 0, 0);
    write(weights, 0x20000, 0);
    assert!(!state.null_mirror_weights());

    // Reuse the very same table and pipeline across the transition.
    write(weights, 0x20000, 256);
    assert!(!state.null_mirror_weights());
    write(weights, 0, 48);
    assert!(state.null_mirror_weights());
    write(weights, 0x30000, 256);
    assert!(!state.null_mirror_weights());
    std::hint::black_box(&table);
}
