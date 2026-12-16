use super::*;

#[test]
fn mirror_layout_distinguishes_current_from_history() {
    let weights = [(128, 1, 6)];
    let current = (1, 1, 3, 2);
    let history = (2, 1, 5, 2);
    assert!(matches_layout(&weights, &[history, current]));
    assert!(!matches_layout(&[], &[current]));
    assert!(!matches_layout(&[(128, 1, 5)], &[current]));
    assert!(!matches_layout(&weights, &[history]));
    assert!(!matches_layout(&weights, &[(1, 1, 5, 2)]));
    assert!(!matches_layout(&weights, &[(1, 1, 3, 0x82)]));
}
