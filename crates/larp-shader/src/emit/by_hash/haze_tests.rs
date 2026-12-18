//! The haze reconstruction's rules, without game files: each replaces one word of the stored
//! code and changes only the operand it is meant to.
use super::{code_rules_for, lds_rule};

/// CS_ReconstructRaymarchClassifiedNoAlpha 982f3cccd5c04294, ...Full d9978c76c746d809: the
/// length and key of the code, and the v_cndmask_b32 that chooses the history's share.
const PROGRAMS: [(usize, u64, usize); 2] =
    [(16640, 0xf0be_87b0_bd37_d69e, 0x26ec), (18368, 0xdff4_546b_752d_2394, 0x2b40)];

const INLINE_0: u32 = 128;
const INLINE_HALF: u32 = 240;
const INLINE_1: u32 = 242;
const V_ADD_F32: u32 = 3;
const V_FMAC_F32: u32 = 0x2b;

#[test]
fn haze_rules_bound_six_channels_by_one_deviation_and_halve_the_share_of_old_texels() {
    for (len, fnv, share) in PROGRAMS {
        assert_eq!(lds_rule(len, fnv), None);
        let (mut below, mut above, mut halved) = (Vec::new(), Vec::new(), 0);
        let mut places = Vec::new();
        for rule in code_rules_for(len, fnv) {
            assert!(rule.every_host);
            assert_eq!((rule.from % 4, rule.to, rule.words.len()), (0, rule.from + 4, 1));
            assert!(rule.to <= len && !places.contains(&rule.from));
            places.push(rule.from);
            let word = rule.words[0];
            let (source, deviation) = (word & 0x1ff, (word >> 9) & 0xff);
            match word >> 25 {
                _ if rule.from == share + 4 => {
                    assert_eq!(source, INLINE_HALF);
                    halved += 1;
                }
                V_ADD_F32 => {
                    assert_eq!(source, INLINE_0, "mean - (0 + deviation)");
                    below.push(deviation);
                }
                V_FMAC_F32 => {
                    assert_eq!(source, INLINE_1, "mean + 1.0 * deviation");
                    above.push(deviation);
                }
                other => panic!("{:#x}: operation {other:#x}", rule.from),
            }
        }
        below.sort_unstable();
        above.sort_unstable();
        assert_eq!((below.len(), halved), (6, 1));
        assert_eq!(below, above, "the same six deviations on both sides");
        assert_eq!(code_rules_for(len + 4, fnv).count() + code_rules_for(len, fnv ^ 1).count(), 0);
    }
}
