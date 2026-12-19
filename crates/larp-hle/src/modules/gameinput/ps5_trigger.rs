//! The PS5 build's trigger effects as the title builds them, and the
//! DualSense's 11 bytes for each. The kinds and their values (bytes from the
//! object's +0x10) are the PS5 handler's; the encodings are the pad's own.
//! Ported from lobomfz/VIctory-xmem#273 (`pad_effects.rs`, `dualsense.rs`).

/// PS5-style adaptive trigger effect intensity (`LARP_DS_TRIGGER_STRENGTH` and
/// live F10 setting): scales resistance and vibration amplitude while keeping
/// active zones non-zero on `Weak`/`Medium` and cleanly releasing on `Off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Intensity {
    Strong = 0,
    Medium = 1,
    Weak = 2,
    Off = 3,
}

impl Intensity {
    pub(super) fn parse(raw: Option<&str>) -> Self {
        let Some(val) = raw.map(str::trim) else {
            return Self::Strong;
        };
        if val.eq_ignore_ascii_case("off")
            || val == "0"
            || val.eq_ignore_ascii_case("false")
            || val.eq_ignore_ascii_case("none")
        {
            return Self::Off;
        }
        if val.eq_ignore_ascii_case("weak") || val.eq_ignore_ascii_case("low") {
            return Self::Weak;
        }
        if val.eq_ignore_ascii_case("medium") || val.eq_ignore_ascii_case("mid") {
            return Self::Medium;
        }
        Self::Strong
    }

    pub(super) fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Medium,
            2 => Self::Weak,
            3 => Self::Off,
            _ => Self::Strong,
        }
    }

    fn scale_strength(self, strength: u8) -> u8 {
        let s = strength.clamp(1, 8);
        match self {
            Self::Strong => s,
            Self::Medium => ((u16::from(s) * 2 + 1) / 3).clamp(1, 8) as u8,
            Self::Weak => ((u16::from(s) + 1) / 3).clamp(1, 8) as u8,
            Self::Off => 0,
        }
    }
}

/// Scales an encoded 11-byte DualSense trigger payload (`0x21` Feedback,
/// `0x25` Weapon, `0x26` Vibration) by `intensity`.
///
/// - `Strong` returns `effect` unchanged.
/// - `Off` returns `[0; 11]` so the pad loop releases any active trigger (`0x05`).
/// - `Medium` and `Weak` scale each active zone's 1..=8 strength while keeping
///   every active zone >= 1 so active effects never accidentally latch at 0.
pub(super) fn scale_encoded(mut effect: [u8; 11], intensity: Intensity) -> [u8; 11] {
    if intensity == Intensity::Strong || effect[0] == 0 {
        return effect;
    }
    if intensity == Intensity::Off {
        return [0u8; 11];
    }
    match effect[0] {
        0x21 | 0x26 => {
            let active = u16::from_le_bytes([effect[1], effect[2]]);
            let packed = u32::from_le_bytes([effect[3], effect[4], effect[5], effect[6]]);
            let mut scaled = 0u32;
            for zone in 0..10 {
                if active & (1u16 << zone) != 0 {
                    let s = (((packed >> (3 * zone)) & 7) as u8) + 1;
                    let next = intensity.scale_strength(s);
                    scaled |= u32::from(next.saturating_sub(1) & 7) << (3 * zone);
                }
            }
            effect[3..7].copy_from_slice(&scaled.to_le_bytes());
        }
        0x25 => {
            let s = (effect[3] & 7) + 1;
            effect[3] = intensity.scale_strength(s).saturating_sub(1) & 7;
        }
        _ => {}
    }
    effect
}

/// `effect` unless it makes the trigger vibrate (`0x26`): resistance (`0x21`,
/// `0x25`) is not vibration.
pub(super) fn without_vibration(effect: [u8; 11]) -> [u8; 11] {
    if effect[0] == 0x26 { [0; 11] } else { effect }
}

/// A trigger effect, as the title describes it (the PS5 build's modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    Off,
    /// Resistance from `position` (0-9) on, `strength` 1-8.
    Feedback {
        position: u8,
        strength: u8,
    },
    /// Resistance between `start` (2-7) and `end` (start+1..=8) that gives way.
    Weapon {
        start: u8,
        end: u8,
        strength: u8,
    },
    /// Vibration from `position` (0-9) on.
    Vibration {
        position: u8,
        amplitude: u8,
        frequency: u8,
    },
    /// Resistance per zone, 0-8 each.
    MultiFeedback([u8; 10]),
    /// Vibration per zone, amplitude 0-8 each, at `frequency` Hz.
    MultiVibration {
        frequency: u8,
        amplitudes: [u8; 10],
    },
    /// Resistance rising (or falling) from `start` to `end`.
    Slope {
        start: u8,
        end: u8,
        start_strength: u8,
        end_strength: u8,
    },
}

/// The controller's 11 bytes for `effect`.
pub(super) fn encode(effect: Trigger) -> [u8; 11] {
    let mut out = [0u8; 11];
    let zones = |out: &mut [u8; 11], mode: u8, strengths: &[u8; 10]| {
        let (mut active, mut force) = (0u16, 0u32);
        for (i, &s) in strengths.iter().enumerate() {
            if s > 0 {
                active |= 1 << i;
                force |= u32::from((s.min(8) - 1) & 7) << (3 * i);
            }
        }
        if active == 0 {
            out[0] = 0x05;
            return;
        }
        out[0] = mode;
        out[1..3].copy_from_slice(&active.to_le_bytes());
        out[3..7].copy_from_slice(&force.to_le_bytes());
    };
    match effect {
        Trigger::Off => out[0] = 0x05,
        Trigger::Feedback { position, strength } => {
            let mut s = [0u8; 10];
            for z in s.iter_mut().skip(usize::from(position.min(9))) {
                *z = strength;
            }
            zones(&mut out, 0x21, &s);
        }
        Trigger::Weapon {
            start,
            end,
            strength,
        } => {
            let (start, end) = (start.clamp(2, 7), end.clamp(start.clamp(2, 7) + 1, 8));
            if strength == 0 {
                out[0] = 0x05;
            } else {
                let mask: u16 = (1 << start) | (1 << end);
                out[0] = 0x25;
                out[1..3].copy_from_slice(&mask.to_le_bytes());
                out[3] = (strength.min(8) - 1) & 7;
            }
        }
        Trigger::Vibration {
            position,
            amplitude,
            frequency,
        } => {
            let mut s = [0u8; 10];
            for z in s.iter_mut().skip(usize::from(position.min(9))) {
                *z = amplitude;
            }
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                zones(&mut out, 0x26, &s);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
        Trigger::MultiFeedback(s) => zones(&mut out, 0x21, &s),
        Trigger::MultiVibration {
            frequency,
            amplitudes,
        } => {
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                zones(&mut out, 0x26, &amplitudes);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
        Trigger::Slope {
            start,
            end,
            start_strength,
            end_strength,
        } => {
            let (start, end) = (start.min(8), end.clamp(start.min(8) + 1, 9));
            let slope =
                (f32::from(end_strength) - f32::from(start_strength)) / f32::from(end - start);
            let mut s = [0u8; 10];
            for (i, z) in s.iter_mut().enumerate() {
                let i = i as u8;
                if i >= start {
                    *z = if i <= end {
                        (f32::from(start_strength) + slope * f32::from(i - start)).round() as u8
                    } else {
                        end_strength
                    };
                }
            }
            zones(&mut out, 0x21, &s);
        }
    }
    out
}

/// How the title's trigger effects reach the pad (`LARP_DS_TRIGGER_STYLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Style {
    /// No trigger effects at all: both triggers free.
    Off,
    /// As the title builds them.
    Game,
    /// A vehicle's L2 and R2 as pedals, and each known weapon's triggers its
    /// own (see [`enhance_on`]); the rest as the title builds it.
    Enhanced,
}

impl Style {
    pub(super) fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("enhanced") || v == "1" => Self::Enhanced,
            Some(v) if v.eq_ignore_ascii_case("off") => Self::Off,
            _ => Self::Game,
        }
    }
}

/// The title's brake in a vehicle: L2 resistance only past its first zones
/// (the free travel first; the title starts it at zone 5 to 7). Aiming has
/// resistance from the first zone.
pub(super) fn is_vehicle_brake(effect: Trigger) -> bool {
    matches!(effect, Trigger::MultiFeedback(z)
        if z[..3].iter().all(|&s| s == 0) && z[3..].iter().any(|&s| s > 0))
}

/// The R2 notch in a vehicle: one bump in one zone past the middle.
pub(super) fn is_throttle_notch(effect: Trigger) -> bool {
    matches!(effect, Trigger::MultiFeedback(z)
        if z.iter().filter(|&&s| s > 0).count() == 1 && z[..5].iter().all(|&s| s == 0))
}

/// The [`Style::Enhanced`] options (F10, Triggers page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Options {
    /// The weapons' R2 pull: 0 off, 1 light (the same for all), 2 adaptive
    /// (each group its own).
    pub weapons: u8,
    /// Firing vibration: 0 off, 1 light, 2 normal, 3 strong.
    pub bursts: u8,
    /// L2 while aiming: 0 off, 1 light (the same for all), 2 adaptive (heavier
    /// with heavier weapons).
    pub aim: u8,
    /// A vehicle's brake (L2): 0 off, 1 light, 2 medium, 3 firm.
    pub brake: u8,
    /// A vehicle's throttle (R2): 0 off, 1 the lightest resistance all the way.
    pub throttle: u8,
    /// A vehicle's brake buzzes gently once pressed to its end.
    pub brake_buzz: bool,
    /// A grenade's R2 clicks at its very end ([`idle_r2`]).
    pub throw_click: bool,
    /// Both triggers are free while the weapon wheel is held open (L1).
    pub wheel_free: bool,
    /// A vehicle's L2 while it reverses (the title gives it no brake then)
    /// feels like the throttle ([`throttle`]).
    pub reverse: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            weapons: 2,
            bursts: 2,
            aim: 2,
            brake: 2,
            throttle: 1,
            brake_buzz: true,
            throw_click: true,
            wheel_free: true,
            reverse: true,
        }
    }
}

/// [`Options::throttle`]: the lightest resistance the pad has, even from the
/// start (no step).
pub(super) const THROTTLE: Trigger = Trigger::Feedback {
    position: 0,
    strength: 1,
};

/// A vehicle's throttle as [`Options::throttle`] asks (`None`: free).
pub(super) fn throttle(options: Options) -> Option<Trigger> {
    match options.throttle {
        0 => None,
        _ => Some(THROTTLE),
    }
}

/// [`Options::brake_buzz`]: the brake once pressed to its end, a gentle buzz
/// in its last zones, as a brake at its limit.
pub(super) const BRAKE_END: Trigger = Trigger::MultiVibration {
    frequency: 30,
    amplitudes: [0, 0, 0, 0, 0, 0, 0, 1, 2, 2],
};

/// [`Options::aim`]: the lightest even resistance, only over the second half
/// of the pull, with no step in it (the title's starts in steps, which reads
/// as a click).
pub(super) const AIM: Trigger = Trigger::Feedback {
    position: 5,
    strength: 1,
};

/// [`Options::aim`] adaptive: the lightest even resistance (no step), over
/// more of the pull with heavier weapons: a pistol only near the end, a
/// launcher from early on; a weapon not known gets a pistol's.
pub(super) fn aim_of(group: u32) -> Trigger {
    let position = match group {
        group::RIFLE | group::REPEATER | group::SHOTGUN | group::SNIPER => 5,
        group::MG | group::HEAVY => 4,
        group::LAUNCHER => 2,
        _ => 7,
    };
    Trigger::Feedback {
        position,
        strength: 1,
    }
}

/// A vehicle's brake: a short free travel, then resistance that builds to a
/// pedal as firm as `brake` asks; firmer when the title asks for more.
pub(super) fn brake(title: Trigger, brake: u8) -> Trigger {
    let hard = matches!(title, Trigger::MultiFeedback(z) if z.iter().any(|&s| s >= 3));
    let (from, to) = match brake {
        0 => return Trigger::Off,
        1 => (1, 3),
        2 => (2, 6),
        _ => (3, 8),
    };
    Trigger::Slope {
        start: 2,
        end: 8,
        start_strength: if hard { (from + 1).min(8) } else { from },
        end_strength: if hard { (to + 2).min(8) } else { to },
    }
}

/// A weapon group's own triggers in the [`Style::Enhanced`] style, after how
/// such a weapon's real trigger feels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WeaponProfile {
    /// R2 while the weapon is drawn: the pull and where it breaks.
    pub r2: Trigger,
    /// R2 while it fires (the title's firing vibration): the amplitude, and
    /// the frequency (`None`: the title's own).
    pub fire: Option<(u8, Option<u8>)>,
}

/// The title's weapon groups (`joaat("GROUP_<NAME>")`, what its
/// `GET_WEAPONTYPE_GROUP` returns; see `larp_loader::weapon_key`).
pub(super) mod group {
    pub const PISTOL: u32 = 0x18d5_fa97;
    pub const REVOLVER: u32 = 0xbe5b_8969;
    pub const SMG: u32 = 0xc6e9_a5c5;
    pub const RIFLE: u32 = 0x39d5_c192;
    pub const REPEATER: u32 = 0xdc8f_b3e9;
    pub const MG: u32 = 0x451b_04bc;
    pub const SHOTGUN: u32 = 0x3343_1399;
    pub const SNIPER: u32 = 0xb7bb_d827;
    pub const HEAVY: u32 = 0xa27a_4f9f;
    pub const LAUNCHER: u32 = 0x9928_27f7;
    pub const THROWN: u32 = 0x5c4c_5883;
    pub const MELEE: u32 = 0xd493_21d4;
}

/// Each weapon group's profile. A group not listed (melee and thrown, which
/// the title gives no trigger effect, or one not known) keeps the title's.
pub(super) fn weapon_profile(group: u32) -> Option<WeaponProfile> {
    let pull = |start: u8, end: u8, strength: u8| Trigger::Weapon {
        start,
        end,
        strength,
    };
    let (r2, fire) = match group {
        // Pistols: short take-up, a firm wall halfway, a crisp break.
        group::PISTOL => (pull(3, 5, 5), None),
        // Revolvers: a long, heavy double-action pull that breaks at the end.
        group::REVOLVER => (pull(2, 8, 7), None),
        // Sniper rifles: a light, short, clean break.
        group::SNIPER => (pull(4, 5, 3), None),
        // Repeaters (lever and bolt rifles): a medium, clean break.
        group::REPEATER => (pull(3, 5, 4), None),
        // Assault rifles: a longer, firmer pull; about 600 rounds a minute.
        group::RIFLE => (pull(3, 7, 5), Some((6, Some(10)))),
        // SMGs: a light pull; a faster, lighter burst.
        group::SMG => (pull(3, 5, 3), Some((4, Some(14)))),
        // Shotguns: a heavy pull; each shot a full kick at the title's pace.
        group::SHOTGUN => (pull(3, 6, 6), Some((8, None))),
        // Machine guns, and the heavy group (the title's light machine guns):
        // a hard pull, a slow and strong burst.
        group::MG | group::HEAVY => (pull(3, 6, 7), Some((8, Some(9)))),
        // Launchers: a long, very heavy pull.
        group::LAUNCHER => (pull(2, 8, 8), None),
        // Melee attacks with a button; thrown weapons get [`idle_r2`].
        group::MELEE | group::THROWN => return None,
        _ => return None,
    };
    Some(WeaponProfile { r2, fire })
}

/// The grenades among the thrown weapons, by weapon hash (Kerosene's list):
/// a pin to pull. Sticky bombs and molotovs have none.
pub(super) const GRENADES: [u32; 2] = [
    0xc24e_18bf, // Frag Grenade
    0x82ac_e2d4, // Flash Grenade
];

/// R2 for a weapon in hand (its `group` and `hash`) that the title gives no
/// R2 effect at all.
pub(super) fn idle_r2(group: u32, hash: u32) -> Option<Trigger> {
    // A grenade (R2 throws it): free, then a small click at the very end, as
    // a pin pulled.
    (group == group::THROWN && GRENADES.contains(&hash)).then_some(Trigger::Weapon {
        start: 7,
        end: 8,
        strength: 3,
    })
}

/// R2 for a weapon drawn, as [`Options::weapons`] asks.
fn pull_of(profile: WeaponProfile, options: Options) -> Trigger {
    match options.weapons {
        0 => Trigger::Off,
        1 => LIGHT_PULL,
        _ => profile.r2,
    }
}

/// [`Options::weapons`] light: one light, short pull with a soft break, the
/// same for every weapon.
pub(super) const LIGHT_PULL: Trigger = Trigger::Weapon {
    start: 3,
    end: 5,
    strength: 2,
};

/// The title's weapon effect on R2 made `profile`'s.
fn for_weapon(effect: Trigger, profile: WeaponProfile, options: Options) -> Trigger {
    match effect {
        Trigger::Weapon { .. } => pull_of(profile, options),
        Trigger::Vibration {
            position,
            amplitude,
            frequency,
        } => {
            let (amplitude, frequency) = match profile.fire {
                Some((own, rate)) => (own, rate.unwrap_or(frequency)),
                None => (amplitude, frequency),
            };
            let amplitude = match options.bursts {
                0 => return pull_of(profile, options),
                1 => amplitude.div_ceil(2),
                2 => amplitude,
                _ => (amplitude * 3 / 2).min(8),
            };
            Trigger::Vibration {
                position,
                amplitude: amplitude.max(1),
                frequency,
            }
        }
        _ => effect,
    }
}

/// `effect` on L2 (`left`) or R2 in the [`Style::Enhanced`] style, with
/// `weapon` the group of the weapon in hand (0: none): a vehicle's brake and
/// throttle made pedals, aiming made light or free, a weapon group's pull and
/// bursts made its own; anything else as the title built it.
pub(super) fn enhance_on(effect: Trigger, left: bool, weapon: u32, options: Options) -> Trigger {
    if left && is_vehicle_brake(effect) {
        brake(effect, options.brake)
    } else if !left && is_throttle_notch(effect) {
        throttle(options).unwrap_or(Trigger::Off)
    } else if left && matches!(effect, Trigger::MultiFeedback(_)) {
        match options.aim {
            0 => Trigger::Off,
            1 => AIM,
            _ => aim_of(weapon),
        }
    } else if !left && let Some(profile) = weapon_profile(weapon) {
        for_weapon(effect, profile, options)
    } else {
        effect
    }
}

/// The trigger effect of `kind` with the values `v` (the object from +0x10),
/// `None` for a kind that is not a trigger's.
pub(super) fn decode(kind: i32, v: &[u8; 16]) -> Option<Trigger> {
    Some(match kind {
        2 => Trigger::Off,
        3 => Trigger::Feedback {
            position: v[0],
            strength: v[1],
        },
        4 => Trigger::Weapon {
            start: v[0],
            end: v[1],
            strength: v[2],
        },
        5 => Trigger::Vibration {
            position: v[0],
            amplitude: v[1],
            frequency: v[2],
        },
        7 => Trigger::MultiFeedback(v[..10].try_into().unwrap()),
        8 => Trigger::Slope {
            start: v[0],
            end: v[1],
            start_strength: v[2],
            end_strength: v[3],
        },
        9 => Trigger::MultiVibration {
            frequency: v[0],
            amplitudes: v[1..11].try_into().unwrap(),
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_parses() {
        assert_eq!(Style::parse(None), Style::Game);
        assert_eq!(Style::parse(Some(" Enhanced ")), Style::Enhanced);
        assert_eq!(Style::parse(Some("game")), Style::Game);
        assert_eq!(Style::parse(Some("nonsense")), Style::Game);
    }

    #[test]
    fn weapon_groups_get_their_own_triggers() {
        use super::group::*;
        // The groups are joaat("GROUP_<NAME>"), as the title's native returns.
        let joaat = |s: &str| {
            let mut h: u32 = 0;
            for c in s.to_ascii_lowercase().bytes() {
                h = h.wrapping_add(u32::from(c));
                h = h.wrapping_add(h << 10);
                h ^= h >> 6;
            }
            h = h.wrapping_add(h << 3);
            h ^= h >> 11;
            h.wrapping_add(h << 15)
        };
        for (name, value) in [
            ("GROUP_PISTOL", PISTOL),
            ("GROUP_REVOLVER", REVOLVER),
            ("GROUP_SMG", SMG),
            ("GROUP_RIFLE", RIFLE),
            ("GROUP_REPEATER", REPEATER),
            ("GROUP_MG", MG),
            ("GROUP_SHOTGUN", SHOTGUN),
            ("GROUP_SNIPER", SNIPER),
            ("GROUP_HEAVY", HEAVY),
            ("GROUP_LAUNCHER", LAUNCHER),
            ("GROUP_THROWN", THROWN),
            ("GROUP_MELEE", MELEE),
        ] {
            assert_eq!(joaat(name), value, "{name}");
        }
        let o = Options::default();
        // What the title sends for any gun, from a log.
        let pull = Trigger::Weapon { start: 2, end: 6, strength: 3 };
        let burst = Trigger::Vibration { position: 0, amplitude: 4, frequency: 13 };
        let strength = |g, o| match enhance_on(pull, false, g, o) {
            Trigger::Weapon { strength, .. } => strength,
            other => panic!("{other:?}"),
        };
        // Revolvers are heavier than pistols, sniper rifles lightest.
        assert!(strength(REVOLVER, o) > strength(PISTOL, o));
        assert!(strength(SNIPER, o) < strength(PISTOL, o));
        assert_eq!(strength(LAUNCHER, o), 8);
        assert_eq!(
            enhance_on(pull, false, REVOLVER, o),
            Trigger::Weapon { start: 2, end: 8, strength: 7 }
        );
        // The pull option: off frees R2, light is one pull for all.
        let off = Options { weapons: 0, ..o };
        assert_eq!(enhance_on(pull, false, PISTOL, off), Trigger::Off);
        let light = Options { weapons: 1, ..o };
        assert_eq!(enhance_on(pull, false, PISTOL, light), LIGHT_PULL);
        assert_eq!(enhance_on(pull, false, LAUNCHER, light), LIGHT_PULL);
        // Bursts at each group's own pace; shotguns keep the title's.
        assert_eq!(
            enhance_on(burst, false, RIFLE, o),
            Trigger::Vibration { position: 0, amplitude: 6, frequency: 10 }
        );
        assert_eq!(
            enhance_on(burst, false, SMG, o),
            Trigger::Vibration { position: 0, amplitude: 4, frequency: 14 }
        );
        let slow = Trigger::Vibration { position: 0, amplitude: 4, frequency: 3 };
        assert_eq!(
            enhance_on(slow, false, SHOTGUN, o),
            Trigger::Vibration { position: 0, amplitude: 8, frequency: 3 }
        );
        assert_eq!(enhance_on(burst, false, PISTOL, o), burst);
        // The bursts option: off keeps the pull, light halves, strong adds half.
        let off = Options { bursts: 0, ..o };
        assert_eq!(enhance_on(burst, false, RIFLE, off), enhance_on(pull, false, RIFLE, o));
        let light = Options { bursts: 1, ..o };
        assert_eq!(
            enhance_on(burst, false, RIFLE, light),
            Trigger::Vibration { position: 0, amplitude: 3, frequency: 10 }
        );
        let strong = Options { bursts: 3, ..o };
        assert_eq!(
            enhance_on(burst, false, RIFLE, strong),
            Trigger::Vibration { position: 0, amplitude: 8, frequency: 10 }
        );
        // Aiming: adaptive by default (heavier with heavier weapons), light the
        // same for all, or none.
        let aim = Trigger::MultiFeedback([1, 1, 1, 1, 1, 1, 1, 2, 2, 1]);
        // Heavier: the resistance starts earlier in the pull (lower position).
        let aim_start = |g, o| match enhance_on(aim, true, g, o) {
            Trigger::Feedback { position, strength: 1 } => position,
            other => panic!("{other:?}"),
        };
        assert_eq!(aim_start(PISTOL, o), 7);
        assert!(aim_start(RIFLE, o) < aim_start(PISTOL, o));
        assert!(aim_start(LAUNCHER, o) < aim_start(MG, o));
        assert!(aim_start(LAUNCHER, o) > 0);
        assert_eq!(aim_start(0x1234_5678, o), 7);
        let light = Options { aim: 1, ..o };
        assert_eq!(enhance_on(aim, true, LAUNCHER, light), AIM);
        assert_eq!(enhance_on(aim, true, PISTOL, Options { aim: 0, ..o }), Trigger::Off);
        // Melee and thrown weapons, and unknown groups, keep the title's.
        assert_eq!(enhance_on(pull, false, MELEE, o), pull);
        assert_eq!(enhance_on(pull, false, THROWN, o), pull);
        assert_eq!(enhance_on(pull, false, 0x1234_5678, o), pull);
        // Releases stay releases.
        assert_eq!(enhance_on(Trigger::Off, false, RIFLE, o), Trigger::Off);
        // A grenade clicks only at the very end of R2; other thrown weapons
        // (a sticky bomb, a molotov) and other groups have nothing.
        let click = Some(Trigger::Weapon { start: 7, end: 8, strength: 3 });
        assert_eq!(idle_r2(THROWN, 0xc24e_18bf), click);
        assert_eq!(idle_r2(THROWN, 0x82ac_e2d4), click);
        assert_eq!(idle_r2(THROWN, 0x25ea_e03c), None); // Sticky Bomb
        assert_eq!(idle_r2(THROWN, 0x517a_b3f0), None); // Molotov
        assert_eq!(idle_r2(PISTOL, 0xc24e_18bf), None);
        assert_eq!(idle_r2(MELEE, 0), None);
        // Every pull is one the pad takes.
        for g in [PISTOL, REVOLVER, SMG, RIFLE, REPEATER, MG, SHOTGUN, SNIPER, HEAVY, LAUNCHER] {
            let Some(WeaponProfile {
                r2: Trigger::Weapon { start, end, strength },
                ..
            }) = weapon_profile(g)
            else {
                panic!("{g:#x}");
            };
            assert!((2..=7).contains(&start) && end > start && end <= 8);
            assert!((1..=8).contains(&strength));
        }
    }

    #[test]
    fn enhanced_vehicles_get_pedals() {
        let o = Options::default();
        // The title's brake (L2) and R2 notch in a car, from a log.
        let brake_light = Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 0, 2, 1, 1]);
        let brake_hard = Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 2, 3, 2, 2]);
        let notch = Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 0, 1, 0, 0]);
        let aim = Trigger::MultiFeedback([1, 1, 1, 1, 1, 1, 1, 2, 2, 1]);
        assert!(is_vehicle_brake(brake_light) && is_vehicle_brake(brake_hard));
        assert!(is_vehicle_brake(Trigger::MultiFeedback([0, 0, 0, 0, 0, 2, 3, 3, 2, 2])));
        assert!(!is_vehicle_brake(aim) && !is_vehicle_brake(Trigger::Off));
        assert!(is_throttle_notch(notch) && !is_throttle_notch(aim));
        // The throttle: light all the way; or free.
        assert_eq!(enhance_on(notch, false, 0, o), THROTTLE);
        assert_eq!(enhance_on(notch, false, 0, Options { throttle: 0, ..o }), Trigger::Off);
        assert_eq!(Style::parse(Some("off")), Style::Off);
        let pedal = encode(THROTTLE);
        assert_eq!(pedal[0], 0x21);
        assert_eq!(u16::from_le_bytes([pedal[1], pedal[2]]), 0b11_1111_1111);
        // The brake: firmer when the title asks for more, and as the option asks.
        let end_of = |t| match t {
            Trigger::Slope { end_strength, .. } => end_strength,
            other => panic!("{other:?}"),
        };
        assert!(end_of(enhance_on(brake_hard, true, 0, o)) > end_of(enhance_on(brake_light, true, 0, o)));
        let light = end_of(enhance_on(brake_light, true, 0, Options { brake: 1, ..o }));
        let firm = end_of(enhance_on(brake_light, true, 0, Options { brake: 3, ..o }));
        assert!(light < end_of(enhance_on(brake_light, true, 0, o)) && firm == 8);
        assert_eq!(enhance_on(brake_light, true, 0, Options { brake: 0, ..o }), Trigger::Off);
        // A car's pedals win over a weapon in hand.
        assert!(matches!(enhance_on(brake_light, true, group::RIFLE, o), Trigger::Slope { .. }));
        // The brake starts after some free travel; its end buzzes in its last zones.
        let b = encode(brake(brake_hard, 2));
        assert_eq!(u16::from_le_bytes([b[1], b[2]]) & 0b11, 0);
        let end = encode(BRAKE_END);
        assert_eq!(end[0], 0x26);
        assert_eq!(u16::from_le_bytes([end[1], end[2]]), 0b11_1000_0000);
    }

    #[test]
    fn trigger_encodings() {
        assert_eq!(encode(Trigger::Off), [5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // Weapon from 2 to 6 at full strength: the bytes tested on a pad.
        assert_eq!(
            encode(Trigger::Weapon {
                start: 2,
                end: 6,
                strength: 8
            }),
            [0x25, 0x44, 0x00, 0x07, 0, 0, 0, 0, 0, 0, 0]
        );
        // Vibration from zone 4, amplitude 8, 30 Hz: zones 4-9, 7 in each.
        let v = encode(Trigger::Vibration {
            position: 4,
            amplitude: 8,
            frequency: 30,
        });
        let force: u32 = (4..10).map(|z| 7u32 << (3 * z)).sum();
        assert_eq!(v[..3], [0x26, 0xf0, 0x03]);
        assert_eq!(u32::from_le_bytes(v[3..7].try_into().unwrap()), force);
        assert_eq!(v[9], 30);
        // Feedback from zone 5 at strength 3.
        let f = encode(Trigger::Feedback {
            position: 5,
            strength: 3,
        });
        assert_eq!(f[0], 0x21);
        assert_eq!(u16::from_le_bytes([f[1], f[2]]), 0b11_1110_0000);
        assert_eq!(
            u32::from_le_bytes(f[3..7].try_into().unwrap()),
            (5..10).map(|z| 2u32 << (3 * z)).sum::<u32>()
        );
        // Per zone, as the title's multi-position effects send it.
        let m = encode(Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 2, 3, 2, 2]));
        assert_eq!(u16::from_le_bytes([m[1], m[2]]), 0b11_1100_0000);
        assert_eq!(encode(Trigger::MultiFeedback([0; 10]))[0], 0x05);
        // Vibration per zone: zones 7 and 8 at amplitudes 2 and 8, 40 Hz.
        let mv = encode(Trigger::MultiVibration {
            frequency: 40,
            amplitudes: [0, 0, 0, 0, 0, 0, 0, 2, 8, 0],
        });
        assert_eq!(mv[..3], [0x26, 0x80, 0x01]);
        assert_eq!(
            u32::from_le_bytes(mv[3..7].try_into().unwrap()),
            (1 << 21) | (7 << 24)
        );
        assert_eq!(mv[9], 40);
        assert_eq!(
            encode(Trigger::MultiVibration {
                frequency: 0,
                amplitudes: [8; 10]
            })[0],
            0x05
        );
        // A slope from 1 to 8 over zones 0-7.
        let s = encode(Trigger::Slope {
            start: 0,
            end: 7,
            start_strength: 1,
            end_strength: 8,
        });
        assert_eq!(u16::from_le_bytes([s[1], s[2]]), 0x3ff);
        assert_eq!(s[3] & 7, 0);
    }

    #[test]
    fn title_kinds_decode() {
        let mut v = [0u8; 16];
        v[..3].copy_from_slice(&[2, 6, 8]);
        assert_eq!(
            decode(4, &v),
            Some(Trigger::Weapon { start: 2, end: 6, strength: 8 })
        );
        let mut mv = [0u8; 16];
        mv[0] = 30;
        mv[8] = 4;
        mv[9] = 8;
        assert_eq!(
            decode(9, &mv),
            Some(Trigger::MultiVibration {
                frequency: 30,
                amplitudes: [0, 0, 0, 0, 0, 0, 0, 4, 8, 0]
            })
        );
        assert_eq!(decode(2, &v), Some(Trigger::Off));
        assert_eq!(decode(0, &v), None);
    }

    #[test]
    fn intensity_parser_trims_and_scales_encoded_effects() {
        assert_eq!(Intensity::parse(None), Intensity::Strong);
        assert_eq!(Intensity::parse(Some("strong ")), Intensity::Strong);
        assert_eq!(Intensity::parse(Some(" Medium ")), Intensity::Medium);
        assert_eq!(Intensity::parse(Some("weak")), Intensity::Weak);
        assert_eq!(Intensity::parse(Some(" LOW ")), Intensity::Weak);
        assert_eq!(Intensity::parse(Some("off ")), Intensity::Off);
        assert_eq!(Intensity::parse(Some("0 ")), Intensity::Off);

        // Weapon strength 8 (encoded 7): Strong=7, Medium=4 (strength 5), Weak=2 (strength 3), Off=released.
        let weapon = encode(Trigger::Weapon { start: 2, end: 6, strength: 8 });
        assert_eq!(scale_encoded(weapon, Intensity::Strong), weapon);
        assert_eq!(scale_encoded(weapon, Intensity::Medium)[3], 4);
        assert_eq!(scale_encoded(weapon, Intensity::Weak)[3], 2);
        assert_eq!(scale_encoded(weapon, Intensity::Off), [0u8; 11]);

        // Multi-zone vibration preserves active mask and frequency while scaling each zone.
        let vib = encode(Trigger::MultiVibration {
            frequency: 42,
            amplitudes: [0, 0, 0, 0, 0, 0, 0, 2, 8, 0],
        });
        let med = scale_encoded(vib, Intensity::Medium);
        assert_eq!(med[0], 0x26);
        assert_eq!(&med[1..3], &vib[1..3]);
        assert_eq!(med[9], 42);
        let med_packed = u32::from_le_bytes(med[3..7].try_into().unwrap());
        assert_eq!((med_packed >> 21) & 7, 0); // strength 2 -> 1 (encoded 0)
        assert_eq!((med_packed >> 24) & 7, 4); // strength 8 -> 5 (encoded 4)

        let weak = scale_encoded(vib, Intensity::Weak);
        let weak_packed = u32::from_le_bytes(weak[3..7].try_into().unwrap());
        assert_eq!((weak_packed >> 21) & 7, 0); // active zone stays >= 1
        assert_eq!((weak_packed >> 24) & 7, 2); // strength 8 -> 3 (encoded 2)
    }
}
