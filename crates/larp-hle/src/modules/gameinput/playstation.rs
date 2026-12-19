//! PlayStation pads read straight from HID: the PS4's DualShock 4 (both
//! revisions and Sony's wireless adapter) and the PS5's DualSense and
//! DualSense Edge. They are not XInput devices, so without a remapper (Steam
//! Input, DS4Windows) XInput never lists them. Reports can be USB or
//! Bluetooth. A scan thread looks for new pads every [`SCAN`]; each pad has a
//! reader thread that keeps its latest state until the pad goes away, and
//! sends the pad the motor speeds the title last asked for. Auto samples
//! HID beside host pads. New HID button and trigger presses wait up to
//! two polls for a host translation. Sticks and a lone HID pad stay live.
//!
//! Unset, `LARP_DS_TRIGGERS` defaults to on when a PlayStation controller is
//! detected (forwarding the title's PS5 adaptive-trigger effects, light bar, R2
//! vehicle notch and PS5 rumble curve); set `0` to turn them off.
//!
//! The DualShock 4 reading and the rumble reports (both pads, with the CRC
//! that Bluetooth output reports carry) are ported from
//! FrancescoGelosoEterea/VIscosity, commit d8db7a0 (`gameinput/hid.rs`, by
//! marquezini), GPL-3.0 like this crate. Its report layouts are the ones
//! Linux's `hid-playstation` and `hid-sony` drivers read and write. This
//! reader opens Sony's pads only; other HID pads are [`super::generic`]'s.

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

const SONY: u16 = 0x054C;
/// The DualShock 4 wireless adapter: a USB device that sends the USB
/// reports of the pad paired with it, and reports while no pad is.
const DONGLE: u16 = 0x0BA0;

/// The pads we read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sony {
    DualShock4,
    DualSense,
}

impl Sony {
    /// The pad with this vendor and product id, `None` for anything else.
    pub(super) fn of(vendor: u16, product: u16) -> Option<Sony> {
        match (vendor, product) {
            // Both revisions, and the wireless adapter.
            (SONY, 0x05C4 | 0x09CC | DONGLE) => Some(Sony::DualShock4),
            // DualSense and DualSense Edge.
            (SONY, 0x0CE6 | 0x0DF2) => Some(Sony::DualSense),
            _ => None,
        }
    }

    /// The calibration feature report: asking for it switches a pad on
    /// Bluetooth from its short reports to the full ones.
    #[cfg(windows)]
    fn full_reports_feature(self) -> u8 {
        match self {
            Sony::DualShock4 => 0x02,
            Sony::DualSense => 0x05,
        }
    }

    /// The feature report with the pad's Bluetooth address at 1..7: the
    /// DualSense's on both transports, the DualShock 4's over USB only.
    #[cfg(windows)]
    fn pairing_feature(self) -> u8 {
        match self {
            Sony::DualShock4 => 0x12,
            Sony::DualSense => 0x09,
        }
    }

    #[cfg(windows)]
    fn name(self) -> &'static str {
        match self {
            Sony::DualShock4 => "DualShock 4",
            Sony::DualSense => "DualSense",
        }
    }
}

/// One DualSense adaptive-trigger effect: the eleven bytes Sony's output
/// report carries (mode, then ten parameters).
pub(super) type Trigger = [u8; 11];

/// The latest effect on each trigger. Zero mode means no active effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Triggers {
    pub left: Trigger,
    pub right: Trigger,
}

/// Real adaptive-trigger & lightbar presets as the title's PlayStation version sets them
/// (its control settings), for the 1.0.2.1 build.
pub(super) mod title_presets {
    use super::{Trigger, encode_multi_position};

    /// 10-zone `Strength` curves (`0` = disabled, `1..=8` = resistance level).
    pub const RIFLE_SHOTGUN_SNIPER: [u8; 10] = [1, 1, 1, 1, 1, 1, 1, 2, 2, 1];
    pub const VEH_BRAKE_HEAVY: [u8; 10] = [0, 0, 0, 2, 3, 5, 5, 3, 2, 2];

    /// Lightbar RGB colors from `<Category>lightEffects</Category>`.
    pub const LIGHTBAR_MAGENTA: [u8; 3] = [0xF3, 0x30, 0xD9];
    pub const LIGHTBAR_RED: [u8; 3] = [0xFF, 0x00, 0x00];
    pub const LIGHTBAR_AMBER: [u8; 3] = [0x94, 0x4F, 0x00];
    pub const LIGHTBAR_WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

    pub fn resistance(strengths: [u8; 10]) -> Trigger {
        encode_multi_position(0x21, strengths, 0)
    }
}

/// `LARP_DS_TRIGGERS` parsed setting (whitespace-trimmed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TriggerSetting {
    Off,
    Auto,
    ForceOn,
    Test,
    Demo,
}

fn parse_trigger_setting(raw: Option<&str>) -> TriggerSetting {
    let Some(val) = raw.map(str::trim) else {
        return TriggerSetting::Auto;
    };
    if val.is_empty() {
        return TriggerSetting::Auto;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return TriggerSetting::Off;
    }
    match val {
        "1" => TriggerSetting::ForceOn,
        "2" => TriggerSetting::Test,
        "3" => TriggerSetting::Demo,
        _ if val.eq_ignore_ascii_case("on")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("yes") =>
        {
            TriggerSetting::ForceOn
        }
        _ => TriggerSetting::Auto,
    }
}

fn trigger_setting() -> TriggerSetting {
    static SETTING: std::sync::LazyLock<TriggerSetting> = std::sync::LazyLock::new(|| {
        parse_trigger_setting(std::env::var("LARP_DS_TRIGGERS").ok().as_deref())
    });
    *SETTING
}

/// Trimmed boolean flag parser (`1`/`on`/`true`/`yes`).
pub(super) fn parse_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("on")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
    })
}

pub(super) fn env_flag(name: &str) -> bool {
    parse_flag(std::env::var(name).ok().as_deref())
}

/// Whether a PlayStation pad is currently connected (initialized from
/// [`present`] at startup and updated dynamically by the HID scan/reader
/// threads when pads connect or disconnect after launch).
static CONNECTED_NOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a PlayStation pad is open now ([`CONNECTED_NOW`]).
pub(super) fn connected_now() -> bool {
    CONNECTED_NOW.load(std::sync::atomic::Ordering::Acquire)
}

/// Set when the process is exiting so every open pad sends a trigger release
/// (`0x05`) and motor stop `(0, 0)` before termination.
static RELEASING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the startup trigger/notch/rumble hooks should be placed (active
/// immediately if a pad is present or forced on, otherwise in standby until a
/// PlayStation pad connects). `false` when `LARP_DS_TRIGGERS=0`, or in auto
/// mode when `LARP_DUALSENSE=0`.
pub(super) fn hooks_enabled() -> bool {
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => {
            #[cfg(windows)]
            {
                mode() != Mode::Off
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

/// `LARP_DS_TRIGGERS=0`: disable adaptive triggers, title light bar, R2 notch and PS5 rumble curve.
/// `LARP_DS_TRIGGERS=1`: forward the title's DualSense effects & trigger rumble (default when a PlayStation controller is connected, including pads connected after launch).
/// `LARP_DS_TRIGGERS=2`: fixed strong feedback test on both triggers.
/// `LARP_DS_TRIGGERS=3`: the title's PlayStation preset demo (left = brake curve, right = rifle break).
pub(super) fn enabled() -> bool {
    use std::sync::atomic::Ordering;
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => {
            #[cfg(windows)]
            {
                mode() != Mode::Off && CONNECTED_NOW.load(Ordering::Acquire)
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

#[cfg(windows)]
fn sync_active_hooks() {
    let active = enabled();
    larp_loader::vehicle_notch::set_active(active);
    larp_loader::ps5_rumble::set_active(active);
}

pub(super) fn clear_levels() {
    *LEVELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers::default();
}

fn clear_effects() {
    clear_levels();
    *HOOKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers::default();
    *TITLE_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = [None, None];
    *TITLE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Optional DualSense lightbar override via `LARP_DS_LIGHTBAR`
/// (`#RRGGBB`, `RRGGBB`, `red`, `amber`, `magenta`, `white`).
pub(super) fn configured_lightbar() -> Option<[u8; 3]> {
    static LIGHTBAR: std::sync::LazyLock<Option<[u8; 3]>> = std::sync::LazyLock::new(|| {
        let raw = std::env::var("LARP_DS_LIGHTBAR").ok()?;
        parse_lightbar_color(&raw)
    });
    *LIGHTBAR
}

fn parse_lightbar_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("off") {
        return Some([0, 0, 0]);
    }
    if s.eq_ignore_ascii_case("blue") {
        return Some(LIGHTBAR_DEFAULT);
    }
    if s.eq_ignore_ascii_case("red") {
        return Some(title_presets::LIGHTBAR_RED);
    }
    if s.eq_ignore_ascii_case("amber") || s.eq_ignore_ascii_case("orange") {
        return Some(title_presets::LIGHTBAR_AMBER);
    }
    if s.eq_ignore_ascii_case("magenta") || s.eq_ignore_ascii_case("pink") {
        return Some(title_presets::LIGHTBAR_MAGENTA);
    }
    if s.eq_ignore_ascii_case("white") {
        return Some(title_presets::LIGHTBAR_WHITE);
    }
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// A strong vibration on both triggers: full force on every zone. It stays
/// until the process ends, so a pad that takes it is easy to tell from one
/// that does not.
fn test_effect() -> Triggers {
    Triggers {
        left: zone_effect(0x21, 7, 0),
        right: zone_effect(0x21, 7, 0),
    }
}

/// Sends real the title's own PlayStation presets (left = heavy brake curve, right = rifle break).
fn title_demo_effect() -> Triggers {
    Triggers {
        left: title_presets::resistance(title_presets::VEH_BRAKE_HEAVY),
        right: title_presets::resistance(title_presets::RIFLE_SHOTGUN_SNIPER),
    }
}

/// Cleanly disables an adaptive trigger motor (DualSense mode `0x05`).
pub(super) const fn effect_off() -> Trigger {
    [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// Encodes a 10-zone `Strength` array (`0` = zone inactive, `1..=8` = force)
/// into DualSense's 11-byte multi-position payload (`0x21` Feedback,
/// `0x25` Weapon, or `0x26` Vibration with `frequency_hz` at byte 9).
pub(super) fn encode_multi_position(mode: u8, strengths: [u8; 10], frequency_hz: u8) -> Trigger {
    let mut effect = [0u8; 11];
    let mut mask = 0u16;
    let mut packed = 0u32;
    for (zone, &strength) in strengths.iter().enumerate() {
        if strength == 0 {
            continue;
        }
        mask |= 1u16 << zone;
        let force = u32::from(strength.min(8) - 1);
        packed |= force << (3 * zone);
    }
    if mask == 0 {
        return effect_off();
    }
    effect[0] = mode;
    effect[1] = (mask & 0xFF) as u8;
    effect[2] = ((mask >> 8) & 0x03) as u8;
    effect[3..7].copy_from_slice(&packed.to_le_bytes());
    effect[9] = frequency_hz;
    effect
}

/// Sony's uniform zone-bitmask form across all 10 zones (`force` in `0..=7`).
fn zone_effect(mode: u8, force: u8, frequency: u8) -> Trigger {
    let mut effect = [0u8; 11];
    effect[0] = mode;
    effect[1] = 0xFF; // zones 0..7
    effect[2] = 0x03; // zones 8..9
    let force = u32::from(force.min(7));
    let mut bits = 0u32;
    for zone in 0..10 {
        bits |= force << (3 * zone);
    }
    effect[3..7].copy_from_slice(&bits.to_le_bytes());
    effect[9] = frequency;
    effect
}

static HOOKED: std::sync::Mutex<Triggers> = std::sync::Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});
static LEVELS: std::sync::Mutex<Triggers> = std::sync::Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});

fn lock_triggers(slot: &'static std::sync::Mutex<Triggers>) -> Triggers {
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Live PS5-style trigger effect intensity (`0xFF` = not overridden live; falls
/// back to `LARP_DS_TRIGGER_STRENGTH` env var, defaulting to `Strong`).
static LIVE_TRIGGER_INTENSITY: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0xFF);

/// Whether DualSense reports set the motor power level to full
/// (`LARP_DS_FULL_POWER`, default on). The PS5 does (pad in a PS5 replay:
/// same as the console); without it the pad keeps its own, lower trigger
/// power on PC and every trigger effect feels softer than on PS5.
fn full_power() -> bool {
    static FULL: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        !matches!(
            larp_core::switch::word("LARP_DS_FULL_POWER", &["0", "off", "1", "on"]),
            Some("0" | "off")
        )
    });
    *FULL
}

fn configured_trigger_intensity() -> super::ps5_trigger::Intensity {
    static INTENSITY: std::sync::LazyLock<super::ps5_trigger::Intensity> =
        std::sync::LazyLock::new(|| {
            let word = larp_core::switch::word(
                "LARP_DS_TRIGGER_STRENGTH",
                &["strong", "medium", "weak", "off"],
            );
            super::ps5_trigger::Intensity::parse(word)
        });
    *INTENSITY
}

pub(super) fn trigger_intensity() -> super::ps5_trigger::Intensity {
    let raw = LIVE_TRIGGER_INTENSITY.load(std::sync::atomic::Ordering::Acquire);
    if raw == 0xFF {
        configured_trigger_intensity()
    } else {
        super::ps5_trigger::Intensity::from_raw(raw)
    }
}

/// Updates the DualSense trigger effect intensity live from the F10 menu.
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_live_trigger_intensity(spec: &str) {
    let intensity = super::ps5_trigger::Intensity::parse(Some(spec));
    LIVE_TRIGGER_INTENSITY.store(intensity as u8, std::sync::atomic::Ordering::Release);
}

/// The effects to send: the title's own effects (from the hook) when it
/// built any this frame, otherwise the trigger levels GameInput's
/// `SetRumble` carries, scaled by the active [`trigger_intensity`]. With the
/// title's Vibration & Haptics Strength at zero only resistance is left.
pub(super) fn triggers() -> Triggers {
    if RELEASING.load(std::sync::atomic::Ordering::Acquire) || !enabled() {
        return Triggers::default();
    }
    // Debug sanity modes (`LARP_DS_TRIGGERS=2` test, `3` demo) bypass intensity
    // scaling so hardware checks stay deterministic even when strength is Off.
    match trigger_setting() {
        TriggerSetting::Test => return test_effect(),
        TriggerSetting::Demo => return title_demo_effect(),
        _ => {}
    }
    let intensity = trigger_intensity();
    if intensity == super::ps5_trigger::Intensity::Off {
        return Triggers::default();
    }
    let vibrates = super::Feedback::current().enabled();
    let mut raw = if vibrates {
        per_trigger(lock_triggers(&HOOKED), lock_triggers(&LEVELS))
    } else {
        lock_triggers(&HOOKED)
    };
    let style = trigger_style();
    // The weapon in hand is read only for the Enhanced style.
    larp_loader::weapon_key::set_enabled(style == super::ps5_trigger::Style::Enhanced);
    match style {
        super::ps5_trigger::Style::Off => return Triggers::default(),
        super::ps5_trigger::Style::Enhanced => enhance(&mut raw),
        super::ps5_trigger::Style::Game => {}
    }
    if !vibrates {
        raw.left = super::ps5_trigger::without_vibration(raw.left);
        raw.right = super::ps5_trigger::without_vibration(raw.right);
    }
    Triggers {
        left: super::ps5_trigger::scale_encoded(raw.left, intensity),
        right: super::ps5_trigger::scale_encoded(raw.right, intensity),
    }
}

/// Each trigger's effect: the title's own (from the hook) when it has one on
/// that trigger, else the level `SetRumble` carries for it. The title keeps
/// an effect until it changes or releases it, so an effect on one trigger
/// must not hide the other trigger's level.
fn per_trigger(built: Triggers, levels: Triggers) -> Triggers {
    let pick = |own: Trigger, level: Trigger| if own[0] != 0 { own } else { level };
    Triggers {
        left: pick(built.left, levels.left),
        right: pick(built.right, levels.right),
    }
}

/// Resolves the hardware report triggers from the previous sent state and the
/// newly desired state: if a previously active trigger (`mode != 0 && mode != 0x05`)
/// drops to zero, emit `effect_off()` (`0x05`) so the hardware releases it.
pub(super) fn resolve_trigger_transition(sent: Triggers, wanted: Triggers) -> Triggers {
    let transition = |prev: Trigger, next: Trigger| -> Trigger {
        if next[0] != 0 {
            next
        } else if prev[0] != 0 && prev[0] != 0x05 {
            effect_off()
        } else {
            [0u8; 11]
        }
    };
    Triggers {
        left: transition(sent.left, wanted.left),
        right: transition(sent.right, wanted.right),
    }
}

/// The title's trigger levels from `SetRumble` (`params[2]`, `params[3]`).
pub(super) fn set_levels(feedback: super::Feedback, left: f32, right: f32) {
    if RELEASING.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let mut levels = LEVELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !feedback.allows() {
        return;
    }
    *levels = Triggers {
        left: vibration(left),
        right: vibration(right),
    };
    drop(levels);
    log_levels(left, right);
}

/// The last effect the title asked of L2 and of R2 (`None`: none yet), kept
/// as the title built it, so [`enhance`] follows the F10 options and the
/// weapon in hand at once, not only when the title next sends an effect.
static TITLE_EFFECTS: std::sync::Mutex<[Option<super::ps5_trigger::Trigger>; 2]> =
    std::sync::Mutex::new([None, None]);

/// [`super::ps5_trigger::Style::Enhanced`]: `raw` (the title's effects) made
/// the enhanced ones, by the F10 Triggers options and the weapon in hand.
fn enhance(raw: &mut Triggers) {
    use super::ps5_trigger as t;
    let options = trigger_options();
    let titles = *TITLE_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let weapon = larp_loader::weapon_key::group();
    // In a vehicle (as the title's vehicle producer finds it), or while L2 is
    // the title's brake.
    let braking = titles[0].is_some_and(t::is_vehicle_brake);
    let in_vehicle = braking || larp_loader::vehicle_notch::in_vehicle();
    let sides = [
        (titles[0], &mut raw.left, true),
        (titles[1], &mut raw.right, false),
    ];
    for (title, slot, left) in sides {
        if let Some(effect) = title {
            // A release is no effect: the pad loop sends the pad its release.
            let bytes = t::encode(t::enhance_on(effect, left, weapon, options));
            *slot = if bytes[0] == 0x05 { [0; 11] } else { bytes };
        }
    }
    // A grenade, which the title gives no R2 effect, clicks at the end.
    if !in_vehicle
        && options.throw_click
        && raw.right[0] == 0
        && let Some(idle) = t::idle_r2(weapon, larp_loader::weapon_key::hash())
    {
        raw.right = t::encode(idle);
    }
    // While the weapon wheel is held open (L1), both triggers are free: they
    // pick a weapon there, not fire one.
    if !in_vehicle
        && options.wheel_free
        && WHEEL_HELD.load(std::sync::atomic::Ordering::Relaxed)
    {
        raw.left = [0; 11];
        raw.right = [0; 11];
    }
    if in_vehicle {
        // R2 is a throttle pedal even when the title sends it nothing (its
        // notch comes and goes with the throttle).
        if raw.right[0] == 0
            && let Some(pedal) = t::throttle(options)
        {
            raw.right = t::encode(pedal);
        }
        // Stopped or reversing, the title gives L2 no brake: L2 reverses then,
        // so it is a pedal like the throttle.
        if !braking
            && options.reverse
            && raw.left[0] == 0
            && let Some(pedal) = t::throttle(options)
        {
            raw.left = t::encode(pedal);
        }
        // The brake pressed to its end buzzes gently.
        if braking
            && options.brake_buzz
            && options.brake > 0
            && BRAKE_AT_END.load(std::sync::atomic::Ordering::Relaxed)
        {
            raw.left = t::encode(t::BRAKE_END);
        }
    }
}

/// The F10 Triggers options, each at its default where not set.
fn trigger_options() -> super::ps5_trigger::Options {
    use larp_game::settings::TriggerOption as O;
    let get = |o| crate::settings::trigger_option(o);
    let d = super::ps5_trigger::Options::default();
    super::ps5_trigger::Options {
        weapons: get(O::Weapons).unwrap_or(d.weapons),
        bursts: get(O::Bursts).unwrap_or(d.bursts),
        aim: get(O::Aim).unwrap_or(d.aim),
        brake: get(O::Brake).unwrap_or(d.brake),
        throttle: get(O::Throttle).unwrap_or(d.throttle),
        brake_buzz: get(O::BrakeBuzz).map_or(d.brake_buzz, |v| v != 0),
        throw_click: get(O::ThrowClick).map_or(d.throw_click, |v| v != 0),
        wheel_free: get(O::WheelFree).map_or(d.wheel_free, |v| v != 0),
        reverse: get(O::Reverse).map_or(d.reverse, |v| v != 0),
    }
}

/// Whether L2 is pressed (almost) to its end, from the pad's reports: set at
/// 92% of its travel, cleared under 85%, so it does not flicker at the edge.
static BRAKE_AT_END: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether L1, which holds the weapon wheel open, is held, from the pad's
/// reports.
static WHEEL_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Notes the pad's buttons, for [`WHEEL_HELD`].
#[cfg_attr(not(windows), allow(dead_code))]
fn note_buttons(buttons: u32) {
    WHEEL_HELD.store(
        buttons & super::LEFT_SHOULDER != 0,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Notes how far L2 is pressed (0 to 1), for [`BRAKE_AT_END`].
#[cfg_attr(not(windows), allow(dead_code))]
fn note_brake_pull(pull: f32) {
    use std::sync::atomic::Ordering::Relaxed;
    if pull >= 0.92 {
        BRAKE_AT_END.store(true, Relaxed);
    } else if pull < 0.85 {
        BRAKE_AT_END.store(false, Relaxed);
    }
}

/// The triggers' style: the F10 Triggers page's, else `LARP_DS_TRIGGER_STYLE`
/// (`game`, the default, or `enhanced`: a vehicle's triggers as pedals and
/// each weapon group's its own; see [`super::ps5_trigger::enhance_on`]).
fn trigger_style() -> super::ps5_trigger::Style {
    use super::ps5_trigger::Style;
    static ENV: std::sync::LazyLock<Style> = std::sync::LazyLock::new(|| {
        let style = Style::parse(std::env::var("LARP_DS_TRIGGER_STYLE").ok().as_deref());
        tracing::info!("adaptive triggers: style {style:?} (LARP_DS_TRIGGER_STYLE)");
        style
    });
    match crate::settings::trigger_option(larp_game::settings::TriggerOption::Style) {
        Some(0) => Style::Game,
        Some(1) => Style::Enhanced,
        Some(_) => Style::Off,
        None => *ENV,
    }
}

/// `LARP_DS_TRIGGER_LOG=1`: logs every change in what the title asks of L2
/// and R2, to see which effects it builds for which weapon or vehicle. Off by
/// default; at most [`TRIGGER_LOG_MAX`] lines a run.
fn trigger_log() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| env_flag("LARP_DS_TRIGGER_LOG"));
    *ON
}

const TRIGGER_LOG_MAX: u32 = 20_000;

/// Counts a trigger log line; false once the run's lines are used up.
fn trigger_log_line() -> bool {
    static LINES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < TRIGGER_LOG_MAX
}

/// Logs the title's effect for L2 (target 2) or R2 (target 3) when it differs
/// from the last one it sent for that trigger.
#[cfg_attr(not(windows), allow(dead_code))]
fn log_effect(target: u32, kind: i32, values: &[u8; 16]) {
    if !trigger_log() || !(2..=3).contains(&target) {
        return;
    }
    static LAST: std::sync::Mutex<[(i32, [u8; 16]); 2]> = std::sync::Mutex::new([(-1, [0; 16]); 2]);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let slot = &mut last[(target - 2) as usize];
    if *slot == (kind, *values) {
        return;
    }
    *slot = (kind, *values);
    drop(last);
    if !trigger_log_line() {
        return;
    }
    let effect = super::ps5_trigger::decode(kind, values);
    tracing::info!(
        trigger = if target == 2 { "L2" } else { "R2" },
        kind,
        values = ?&values[..11],
        "adaptive triggers: title effect {effect:?}"
    );
}

/// Logs the trigger rumble levels `SetRumble` carries when either moves by
/// 0.05 or more, starts or stops.
fn log_levels(left: f32, right: f32) {
    if !trigger_log() {
        return;
    }
    static LAST: std::sync::Mutex<(f32, f32)> = std::sync::Mutex::new((0.0, 0.0));
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let moved = |was: f32, now: f32| (was - now).abs() >= 0.05 || ((was > 0.0) != (now > 0.0));
    if !moved(last.0, left) && !moved(last.1, right) {
        return;
    }
    *last = (left, right);
    drop(last);
    if trigger_log_line() {
        tracing::info!("adaptive triggers: title trigger rumble L2 {left:.2} R2 {right:.2}");
    }
}

/// `LARP_DS_TRIGGER_RUMBLE=wall`, as [`larp_core::switch::word`] reads it.
fn parse_wall_mode(raw: Option<&str>) -> bool {
    let raw = raw.map(std::ffi::OsStr::new);
    larp_core::switch::word_in("LARP_DS_TRIGGER_RUMBLE", raw, &["wall"]).is_some()
}

fn trigger_rumble_wall() -> bool {
    static WALL: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        parse_wall_mode(std::env::var("LARP_DS_TRIGGER_RUMBLE").ok().as_deref())
    });
    *WALL
}

/// Maps a scalar trigger rumble level (`0.0..=1.0`) to DualSense adaptive-trigger
/// vibration (`0x26`) with dynamic frequency (`28..=80` Hz), or `0x21` rigid wall
/// when `LARP_DS_TRIGGER_RUMBLE=wall`.
fn vibration(level: f32) -> Trigger {
    vibration_for_mode(level, trigger_rumble_wall())
}

fn vibration_for_mode(level: f32, wall: bool) -> Trigger {
    if level <= 0.0 {
        return [0u8; 11];
    }
    let clamped = level.clamp(0.0, 1.0);
    let force = (clamped * 7.0).round() as u8;
    // Preserve #875: never emit all-zones-enabled mode 0x26/0x21 with packed
    // force=0, which DualSense latches as resistance level 1.
    if force == 0 {
        return [0u8; 11];
    }
    if wall {
        zone_effect(0x21, force, 0)
    } else {
        let freq = (28.0 + clamped * 52.0).round() as u8;
        zone_effect(0x26, force, freq)
    }
}

/// Where the title's `pad` class apply lives in the 1.0.2.1 image, and the
/// vtable slot that holds it (also the base vtable's slot 22).
#[cfg(windows)]
const APPLY_RVA: usize = 0xc16250;
#[cfg(windows)]
const APPLY_SLOT_RVA: usize = 0x65f1cf0;
/// Upper bound on the mapped image, for validating pointers the title passes.
#[cfg(windows)]
const IMAGE_MAX: usize = 0xb06c200;

/// The light bar colour the title's own effects asked for last (target 4 of
/// its effect objects: type 1 sets the colour from the bytes at +0x10, type 2
/// puts the default back), as the PS5 build shows it (police lights and the
/// like). From lobomfz/VIctory-xmem#273 (`pad_effects.rs`). `None`: the pad's
/// own colour, or `LARP_DS_LIGHTBAR`'s.
static TITLE_LIGHTBAR: std::sync::Mutex<Option<[u8; 3]>> = std::sync::Mutex::new(None);

/// Optional live override set from the F10 settings menu:
/// - `None`: no menu override yet (follow `LARP_DS_LIGHTBAR` env, else title)
/// - `Some(None)`: menu explicitly picked `dynamic` (follow title)
/// - `Some(Some(rgb))`: menu picked a fixed color (or `off`)
static LIVE_LIGHTBAR: std::sync::Mutex<Option<Option<[u8; 3]>>> = std::sync::Mutex::new(None);

/// Updates the DualSense light bar live from the F10 settings menu (`None` or
/// `"dynamic"` returns control to the title's live PS5 light bar effects).
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_live_lightbar(spec: Option<&str>) {
    let parsed = spec.and_then(|s| {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("dynamic") {
            None
        } else {
            parse_lightbar_color(s)
        }
    });
    if parsed.is_none() {
        let mut title = TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if title.is_none() {
            *title = Some(LIGHTBAR_DEFAULT);
        }
    }
    *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(parsed);
}

/// The light bar to show: live F10 override when chosen, else `LARP_DS_LIGHTBAR`,
/// else the title's live PS5 light bar colour.
pub(super) fn lightbar() -> Option<[u8; 3]> {
    let live = *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match live {
        Some(Some(rgb)) => Some(rgb),
        Some(None) => *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        None => configured_lightbar().or_else(|| {
            *TITLE_LIGHTBAR
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }),
    }
}

/// The colour the PS5 build puts back with a type 2 effect on the light bar.
const LIGHTBAR_DEFAULT: [u8; 3] = [0, 0, 0x40];

/// Points the title's pad apply at [`apply_hook`], which forwards the effects
/// it builds and then runs the original, and installs the PS5 R2 vehicle notch
/// and rumble curve. Placed unless `LARP_DS_TRIGGERS=0` (or `LARP_DUALSENSE=0`
/// in auto mode), and only when the slot still holds the expected function.
/// Hooks activate automatically when a PlayStation pad is present at startup or
/// connects later, leaving Xbox controllers untouched while none is connected.
#[cfg(windows)]
pub(super) fn install_hook() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    CONNECTED_NOW.store(present(), Ordering::Release);
    if !hooks_enabled() {
        tracing::debug!("adaptive triggers: disabled (LARP_DS_TRIGGERS=0 or LARP_DUALSENSE=0)");
        return;
    }
    let active = enabled();
    let Some(base) = crate::runtime::main_image() else {
        return;
    };
    let size = crate::runtime::image_size(base);
    if APPLY_SLOT_RVA + std::mem::size_of::<usize>() > size {
        return;
    }
    let slot = (base + APPLY_SLOT_RVA) as *mut usize;
    let original = base + APPLY_RVA;
    // SAFETY: the slot is in the mapped image's read-only data.
    if unsafe { std::ptr::read_volatile(slot) } != original {
        tracing::debug!("adaptive triggers: the pad apply slot is not this build's");
        return;
    }
    let mut old = 0;
    // SAFETY: the slot is inside the mapped image.
    if unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        )
    } == 0
    {
        tracing::warn!("adaptive triggers: could not make the pad apply slot writable");
        return;
    }
    // SAFETY: writable now, and the original is called before it is replaced.
    unsafe { std::ptr::write_volatile(slot, apply_hook as *const () as usize) };
    // SAFETY: restore the page's protection.
    unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            old,
            &mut old,
        )
    };
    ORIGINAL.store(original, Ordering::Release);
    if active {
        tracing::info!("adaptive triggers: forwarding the title's DualSense effects");
    } else {
        tracing::info!(
            "adaptive triggers: hooks ready in standby (will activate automatically when a PlayStation pad connects; LARP_DS_TRIGGERS=0 disables)"
        );
    }
    let log = env_flag("LARP_PAD_EFFECTS_LOG");
    // SAFETY: `base` is the mapped title image (`size` bytes) and title
    // code is not running yet.
    unsafe {
        larp_loader::vehicle_notch::install(base, size, log, active);
        larp_loader::ps5_rumble::install(base, size, active);
        larp_loader::weapon_key::install(base, size, trigger_log());
    }
}

#[cfg(windows)]
static ORIGINAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn apply_hook(
    pad: *mut std::ffi::c_void,
    list: *const std::ffi::c_void,
) -> u8 {
    use std::sync::atomic::Ordering;
    larp_loader::vehicle_notch::set_pad(pad as usize);
    let original = ORIGINAL.load(Ordering::Acquire);
    if original == 0 {
        return 0;
    }
    // SAFETY: the slot held this function until [`install_hook`] replaced it.
    let original: unsafe extern "system" fn(*mut std::ffi::c_void, *const std::ffi::c_void) -> u8 =
        unsafe { std::mem::transmute(original) };
    // SAFETY: forwarded from the title's call.
    let result = unsafe { original(pad, list) };
    if enabled()
        && !RELEASING.load(Ordering::Acquire)
        && let Some(base) = crate::runtime::main_image()
    {
        // SAFETY: the list is the title's, and `capture` checks every pointer.
        unsafe { capture(base, list) };
    }
    result
}

/// Logs each effect kind and target the first time the title sends it.
#[cfg(windows)]
fn note_target(ty: i32, target: u32) {
    static SEEN: std::sync::Mutex<Vec<(i32, u32)>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() < 64 && !seen.contains(&(ty, target)) {
        seen.push((ty, target));
        tracing::info!(kind = ty, target, "adaptive triggers: first effect of this kind for this target (0/1 motors, 2 L2, 3 R2, 4 light bar)");
    }
}

/// Reads the effect objects the title built and keeps the last one of each
/// trigger. The list is `{ pointer, count }` at `list`.
#[cfg(windows)]
unsafe fn capture(base: usize, list: *const std::ffi::c_void) {
    // The title sends an effect when it changes, not every frame: a trigger
    // keeps its effect until the title sends another or releases it.
    if list.is_null() {
        return;
    }
    // SAFETY: the title passes this layout.
    let objects =
        unsafe { std::ptr::read_unaligned(list.cast::<*const *const std::ffi::c_void>()) };
    let count = unsafe { std::ptr::read_unaligned((list as *const u8).add(8).cast::<u32>()) };
    if objects.is_null() || count == 0 || count > 64 {
        return;
    }
    let in_image = |address: usize, size: usize| {
        address >= base && address.saturating_add(size) <= base.saturating_add(IMAGE_MAX)
    };
    let mut found = lock_triggers(&HOOKED);
    let mut titles = *TITLE_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for index in 0..count as usize {
        // SAFETY: checked pointer array.
        let object = unsafe { std::ptr::read_unaligned(objects.add(index)) };
        // The objects are heap allocations; only their vtable and getter
        // have to be in the title image.
        if object.is_null() {
            continue;
        }
        // SAFETY: the object starts with its vtable.
        let vtable = unsafe { std::ptr::read_unaligned(object.cast::<usize>()) };
        if !in_image(vtable, 16) {
            continue;
        }
        // SAFETY: the type getter is the object's second vtable method.
        let getter = unsafe { std::ptr::read_unaligned((vtable as *const usize).add(1)) };
        if !in_image(getter, 1) {
            continue;
        }
        let getter: unsafe extern "system" fn(*const std::ffi::c_void) -> i32 =
            unsafe { std::mem::transmute(getter) };
        // SAFETY: a method of this object's vtable.
        let ty = unsafe { getter(object) };
        // SAFETY: the object has its target at +8 and its values from +0x10.
        let target = unsafe { std::ptr::read_unaligned((object as *const u8).add(8).cast::<u32>()) };
        let values = unsafe { std::ptr::read_unaligned((object as *const u8).add(0x10).cast::<[u8; 16]>()) };
        note_target(ty, target);
        log_effect(target, ty, &values);
        // Targets: 0 and 1 the rumble motors (they reach the pad as rumble
        // already), 2 L2, 3 R2, 4 the light bar (lobomfz/VIctory-xmem#273).
        if target == 4 {
            let colour = match ty {
                1 => Some([values[0], values[1], values[2]]),
                2 => Some(LIGHTBAR_DEFAULT),
                _ => None,
            };
            if let Some(colour) = colour {
                *TITLE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(colour);
            }
            continue;
        }
        let slot = match target {
            2 => &mut found.left,
            3 => &mut found.right,
            _ => continue,
        };
        let Some(effect) = super::ps5_trigger::decode(ty, &values) else {
            continue;
        };
        titles[if target == 2 { 0 } else { 1 }] = Some(effect);
        // A release is no effect: the pad loop sends the pad its release.
        let bytes = super::ps5_trigger::encode(effect);
        *slot = if bytes[0] == 0x05 { [0; 11] } else { bytes };
    }
    // Kept with vibration muted too: the title does not send a held effect
    // again, so one dropped here would stay lost. `triggers` does the muting.
    *HOOKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = found;
    *TITLE_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = titles;
}

/// The D-pad hat (low nibble of the first button byte): 0 up, clockwise in
/// eighths, 8 and above centred.
fn hat(value: u8) -> u32 {
    match value & 0xF {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => RIGHT | DOWN,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => LEFT | UP,
        _ => 0,
    }
}

/// Face buttons in the first button byte, the rest in the second and third
/// (the PS button and the mute button have no console pad button). Both pads
/// lay the three bytes out alike; the DualShock 4's Share is the
/// DualSense's Create.
const BUTTONS: [(usize, u8, u32); 11] = [
    (0, 0x10, X), // square
    (0, 0x20, A), // cross
    (0, 0x40, B), // circle
    (0, 0x80, Y), // triangle
    (1, 0x01, LEFT_SHOULDER),
    (1, 0x02, RIGHT_SHOULDER),
    (1, 0x10, VIEW), // create
    (1, 0x20, MENU), // options
    (1, 0x40, LEFT_STICK),
    (1, 0x80, RIGHT_STICK),
    (2, 0x02, VIEW), // touchpad click
];

/// Offsets of `(sticks, triggers, buttons)` inside a Sony HID input report.
fn report_offsets(pad: Sony, report_id: u8, bluetooth: bool) -> Option<(usize, usize, usize)> {
    match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => Some((1, 5, 8)),
        (Sony::DualSense, 0x31, true) => Some((2, 6, 9)),
        (Sony::DualSense, 0x01, true) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x01, _) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x11, _) => Some((3, 10, 7)),
        _ => None,
    }
}

/// Raw `(create_or_share_held, touchpad_click_held)` bits for a Sony HID report.
#[cfg(any(windows, test))]
fn raw_clicks(pad: Sony, report: &[u8], bluetooth: bool) -> (bool, bool) {
    let Some(&report_id) = report.first() else {
        return (false, false);
    };
    let Some((_, _, buttons)) = report_offsets(pad, report_id, bluetooth) else {
        return (false, false);
    };
    if report.len() < buttons + 3 {
        return (false, false);
    }
    let bytes = &report[buttons..buttons + 3];
    (bytes[1] & 0x10 != 0, bytes[2] & 0x02 != 0)
}

/// Applies a split-click right-half override (`VIEW` -> `MENU`) while keeping
/// `VIEW` set if Create/Share is held simultaneously.
#[cfg(any(windows, test))]
fn apply_split_click(state: &mut PadState, create_held: bool) {
    if !create_held {
        state.buttons &= !VIEW;
    }
    state.buttons |= MENU;
}

/// A stick byte (0 to 255, the hardware's centre 128) as -1 to 1 with the
/// centre exactly 0: 128 steps below it, 127 above. Centred on 127.5
/// instead, a stick at rest read +1/255 on every axis. Not a calibration
/// and no dead zone: the ends still reach -1 and 1, and the gameplay
/// response (`super::sticks`) is unchanged. Adapted from recompdev/tequila
/// v0.3.0 (49973e7, GPL-3.0).
fn stick_axis(v: u8) -> f32 {
    let from_centre = f32::from(v) - 128.0;
    (from_centre / if v < 128 { 128.0 } else { 127.0 }).clamp(-1.0, 1.0)
}

/// The pad in one input report, `None` for a report of another kind.
/// `bluetooth`: the pad is connected over Bluetooth, where the DualSense's
/// full report is 0x31 (one byte further in) and 0x01 is the short report
/// the pad sends before it was asked for the full one. The DualShock 4's
/// 0x01 is the same report over USB and Bluetooth (buttons before the
/// triggers, as in the DualSense's short one), and its full Bluetooth report
/// 0x11 is that two bytes further in; 0x11 is never a USB report, so it
/// needs no transport.
pub(super) fn parse(pad: Sony, report: &[u8], bluetooth: bool) -> Option<PadState> {
    // Offsets of the sticks (LX LY RX RY), the triggers (L2 R2) and the
    // three button bytes.
    let (sticks, triggers, buttons) = report_offsets(pad, *report.first()?, bluetooth)?;
    if report.len() < sticks + 4 || report.len() < triggers + 2 || report.len() < buttons + 3 {
        return None;
    }
    let bytes = &report[buttons..buttons + 3];
    // 0 to 255 with 128 centred; down is positive on the pad, up here.
    let axis = stick_axis;
    Some(PadState {
        buttons: BUTTONS
            .iter()
            .filter(|&&(byte, mask, _)| bytes[byte] & mask != 0)
            .fold(hat(bytes[0]), |all, &(_, _, bit)| all | bit),
        left_trigger: f32::from(report[triggers]) / 255.0,
        right_trigger: f32::from(report[triggers + 1]) / 255.0,
        left_x: axis(report[sticks]),
        left_y: -axis(report[sticks + 1]),
        right_x: axis(report[sticks + 2]),
        right_y: -axis(report[sticks + 3]),
    })
}

/// The Bluetooth address in a pairing feature report (0x09, the address at
/// 1..7 on both transports), `None` when it is too short or all zeros.
fn mac(pairing: &[u8]) -> Option<[u8; 6]> {
    let mac: [u8; 6] = pairing.get(1..7)?.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

/// The Bluetooth address in the serial number Windows gives a Bluetooth HID
/// device (twelve hex digits, the first byte first as the address is
/// written; separators allowed), in the pairing report's order (last byte
/// first), `None` for anything else. A DualShock 4 on Bluetooth has no
/// pairing report to ask, and without the address its USB twin is not
/// recognised: only that is lost when this reads nothing.
fn serial_mac(serial: &str) -> Option<[u8; 6]> {
    let digits: Vec<u8> = serial
        .bytes()
        .filter(|c| !matches!(c, b':' | b'-'))
        .map(|c| char::from(c).to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    if digits.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    // Last byte first.
    for (byte, pair) in mac.iter_mut().rev().zip(digits.chunks(2)) {
        *byte = pair[0] << 4 | pair[1];
    }
    (mac != [0; 6]).then_some(mac)
}

/// The DualShock 4 adapter's report while no pad is paired with it: bit 2
/// of byte 31 of its 64-byte USB report, which a pad (wired or through the
/// adapter) leaves clear (as Linux's `hid-sony` reads it).
fn dongle_empty(report: &[u8]) -> bool {
    report.len() >= 64 && report[0] == 0x01 && report[31] & 0x04 != 0
}

/// CRC-32 (IEEE) as Sony's Bluetooth output reports carry it.
pub(super) fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for byte in parts.iter().flat_map(|p| p.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// DualSense-specific output-report options controlling the lightbar, VCM
/// audio-haptics mux, and firmware rumble emulation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DualSenseOutput {
    /// Optional RGB lightbar colour to include in this output report.
    pub lightbar: Option<[u8; 3]>,
    /// When true, USB 4-channel WASAPI audio haptics owns the VCM actuators,
    /// so HID rumble flags (`valid_flag0` 0x01/0x02, `valid_flag2` 0x04) must
    /// stay cleared (setting them mutes USB channels 3–4). Also set while a
    /// Bluetooth pad's 0x32 haptics stream (#3351) owns them.
    pub audio_haptics_active: bool,
    /// Opt in to Sony's firmware >= 2.24 improved HID rumble emulation
    /// (`COMPATIBLE_VIBRATION2`, `valid_flag2 |= 0x04`) via `LARP_DS_RUMBLE_V2=1`.
    /// When false (default), keeps stock v1 rumble (`valid_flag0 = 0x03`) when
    /// audio haptics is not streaming so older firmware and Bluetooth match `main`.
    pub rumble_v2: bool,
}

/// The output report that sets the motors (`low` the left, heavy one;
/// `high` the right, light one) and, on a DualSense, the adaptive-trigger
/// effects in `triggers`. Over Bluetooth the report is 78 bytes ending in
/// its CRC (seeded with 0xA2, the HID output header). Windows takes a write
/// as long as the device's longest output report (`length`, 547 bytes for
/// these pads over Bluetooth), so the report is padded with zeros to that
/// after the CRC, which stays at 74.
#[cfg(test)]
pub(super) fn rumble_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
) -> Vec<u8> {
    rumble_report_with_options(
        pad,
        bluetooth,
        length,
        low,
        high,
        triggers,
        DualSenseOutput::default(),
    )
}

#[cfg(any(windows, test))]
pub(super) fn rumble_report_with_lightbar(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
) -> Vec<u8> {
    rumble_report_with_options(
        pad,
        bluetooth,
        length,
        low,
        high,
        triggers,
        DualSenseOutput {
            lightbar,
            ..Default::default()
        },
    )
}

pub(super) fn rumble_report_with_options(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
    opts: DualSenseOutput,
) -> Vec<u8> {
    let (low, high) = ((low >> 8) as u8, (high >> 8) as u8);
    // DualSense USB report 0x02 is 48 bytes so `valid_flag2` (byte 39) and
    // lightbar fields (bytes 45..47) are always inside the packet.
    let min_usb = if pad == Sony::DualSense { 48 } else { 32 };
    let mut r = vec![0u8; if bluetooth { 78 } else { length.max(min_usb) }];
    // Where the part both transports share (flags, then the motors) starts.
    let common = match (pad, bluetooth) {
        (Sony::DualSense, false) => {
            r[0] = 0x02;
            1
        }
        (Sony::DualSense, true) => {
            r[0] = 0x31;
            r[1] = 0x00; // sequence 0
            r[2] = 0x10; // the tag Sony's driver sends
            3
        }
        (Sony::DualShock4, false) => {
            r[0] = 0x05;
            1
        }
        (Sony::DualShock4, true) => {
            r[0] = 0x11;
            r[1] = 0xC0; // a HID report, with a CRC
            3
        }
    };
    match pad {
        Sony::DualShock4 => {
            r[common] = 0x01;
            r[common + 3] = high;
            r[common + 4] = low;
            if let Some([red, green, blue]) = opts.lightbar
                && r.len() > common + 7
            {
                // DS4_OUTPUT_VALID_FLAG0_LED (0x02): RGB at common+5..=common+7
                // (USB bytes 6..=8, Bluetooth bytes 8..=10).
                r[common] |= 0x02;
                r[common + 5] = red;
                r[common + 6] = green;
                r[common + 7] = blue;
            }
        }
        Sony::DualSense => {
            // Enable HID rumble emulation only when audio haptics does not own
            // the VCM actuators and a motor level is non-zero. Leaving these
            // flags cleared stops emulated rumble and restores USB ch 3-4 audio
            // haptics without touching unrelated power_save_control bits.
            if !opts.audio_haptics_active && (low > 0 || high > 0) {
                r[common] |= 0x02; // DS_OUTPUT_VALID_FLAG0_HAPTICS_SELECT
                if opts.rumble_v2 {
                    r[common + 38] |= 0x04; // DS_OUTPUT_VALID_FLAG2_COMPATIBLE_VIBRATION2 (fw >= 2.24)
                } else {
                    r[common] |= 0x01; // DS_OUTPUT_VALID_FLAG0_COMPATIBLE_VIBRATION (default v1)
                }
                r[common + 2] = high;
                r[common + 3] = low;
            }
            if triggers.right[0] != 0 {
                r[common] |= 0x04;
                r[common + 10..common + 21].copy_from_slice(&triggers.right);
            }
            if triggers.left[0] != 0 {
                r[common] |= 0x08;
                r[common + 21..common + 32].copy_from_slice(&triggers.left);
            }
            if full_power() && r.len() > common + 36 {
                // DS_OUTPUT_VALID_FLAG1_MOTOR_POWER_LEVEL (0x40); USB byte 37 /
                // Bluetooth byte 39: trigger reduction (low nibble) and rumble
                // reduction (high nibble), both 0: full power.
                r[common + 1] |= 0x40;
                r[common + 36] = 0;
            }
            if let Some([red, green, blue]) = opts.lightbar
                && r.len() > common + 46
            {
                // DS_OUTPUT_VALID_FLAG1_LIGHTBAR_CONTROL_ENABLE (0x04)
                r[common + 1] |= 0x04;
                r[common + 38] |= 0x02; // lightbar setup enable
                r[common + 41] = 0x02; // enable LEDs immediately
                r[common + 44] = red;
                r[common + 45] = green;
                r[common + 46] = blue;
            }
        }
    }
    if bluetooth {
        let crc = crc32(&[&[0xA2], &r[..74]]);
        r[74..].copy_from_slice(&crc.to_le_bytes());
        r.resize(length.max(78), 0);
    }
    r
}

/// Builds the shutdown output report sent when the game exits: stops both
/// rumble motors (restoring DualSense audio-haptics readiness), explicitly
/// releases both DualSense adaptive triggers (`0x05`), and optionally restores
/// the default light bar colour if the title changed it.
pub(super) fn release_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    reset_lightbar: bool,
) -> Vec<u8> {
    rumble_report_with_options(
        pad,
        bluetooth,
        length,
        0,
        0,
        Triggers {
            left: effect_off(),
            right: effect_off(),
        },
        DualSenseOutput {
            lightbar: reset_lightbar.then_some(LIGHTBAR_DEFAULT),
            ..Default::default()
        },
    )
}

/// Where a wired DualSense plays USB audio channels 1 and 2. The pad's own
/// default is the headphone jack with its speaker muted, headphones in or
/// not, until an output report selects the speaker (Linux `hid-playstation`
/// does the same: `audio_control` output path 0 or 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioPath {
    Jack,
    Speaker,
}

/// The path a wired DualSense should use: its speaker while the speaker
/// plays the `Pad` group and no headphones are in the pad, else the jack.
pub(super) fn audio_path(speaker_live: bool, headphones: bool) -> AudioPath {
    if speaker_live && !headphones {
        AudioPath::Speaker
    } else {
        AudioPath::Jack
    }
}

/// Adds an audio path switch to a USB DualSense output report (`0x02`); any
/// other report is left as it is. Speaker: output path 3 (the right channel
/// to the speaker, which is fine since the `Pad` group is the same on both),
/// speaker volume 100% and the speaker preamp at 2 (~30%). Jack: path 0, the
/// pad's default.
pub(super) fn with_audio_path(report: &mut [u8], pad: Sony, bluetooth: bool, path: AudioPath) {
    // Offsets from the shared block, which starts at byte 1 of report 0x02.
    const COMMON: usize = 1;
    if pad != Sony::DualSense || bluetooth || report.first() != Some(&0x02) {
        return;
    }
    if report.len() <= COMMON + 37 {
        return;
    }
    // DS_OUTPUT_VALID_FLAG0_AUDIO_CONTROL_ENABLE
    report[COMMON] |= 0x80;
    match path {
        AudioPath::Speaker => {
            // DS_OUTPUT_VALID_FLAG0_SPEAKER_VOLUME_ENABLE
            report[COMMON] |= 0x20;
            report[COMMON + 5] = 0x64; // speaker volume (pad range ~0x3d..0x64)
            report[COMMON + 7] = 3 << 4; // audio_control: output path 3
            // DS_OUTPUT_VALID_FLAG1_AUDIO_CONTROL2_ENABLE
            report[COMMON + 1] |= 0x80;
            report[COMMON + 37] = 0x02; // audio_control2: speaker preamp gain 2
        }
        AudioPath::Jack => report[COMMON + 7] = 0,
    }
}

/// Whether headphones are plugged into a DualSense, from one of its input
/// reports (`DS_STATUS1_HP_DETECT`: bit 0 of byte 54 of report `0x01` over
/// USB, byte 55 of report `0x31` over Bluetooth). `false` for anything else.
pub(super) fn headphones_in(pad: Sony, report: &[u8], bluetooth: bool) -> bool {
    let at = match (pad, report.first(), bluetooth) {
        (Sony::DualSense, Some(0x01), false) => 54,
        (Sony::DualSense, Some(0x31), true) => 55,
        _ => return false,
    };
    report.get(at).is_some_and(|status| status & 0x01 != 0)
}

/// VODKA: whether a Bluetooth link can carry the HD haptics stream, from how
/// often the pad's input reports arrive in the first [`LinkCheck::SPAN`] of a
/// connection. A DualSense on a good link sends 250 or more a second. A link
/// far below that (seen: about 33 a second, in steps of ~30 ms, on a USB
/// adapter that keeps the pad on a power-saving schedule) has no room for the
/// stream's 47 more reports a second either: they crowd the pad's input out,
/// and its controls drop every time it vibrates.
pub(super) struct LinkCheck {
    first: Option<std::time::Instant>,
    reports: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LinkVerdict {
    /// Not long enough yet.
    Pending,
    /// Input reports a second, at or above the minimum.
    Fast(f64),
    /// Input reports a second, below the minimum.
    Slow(f64),
}

impl LinkCheck {
    pub(super) const SPAN: std::time::Duration = std::time::Duration::from_secs(2);
    /// The fewest input reports a second the stream is tried on
    /// (`LARP_DS_BT_MIN_RATE` overrides it).
    pub(super) const MIN_RATE: f64 = 100.0;

    pub(super) fn new() -> Self {
        Self {
            first: None,
            reports: 0,
        }
    }

    /// One more input report at `now`; the verdict once [`Self::SPAN`]
    /// passed since the first.
    pub(super) fn report(&mut self, now: std::time::Instant, min_rate: f64) -> LinkVerdict {
        let first = *self.first.get_or_insert(now);
        self.reports = self.reports.saturating_add(1);
        let span = now.saturating_duration_since(first);
        if span < Self::SPAN {
            return LinkVerdict::Pending;
        }
        // Intervals between reports over the time they took.
        let rate = f64::from(self.reports - 1) / span.as_secs_f64();
        if rate >= min_rate {
            LinkVerdict::Fast(rate)
        } else {
            LinkVerdict::Slow(rate)
        }
    }
}

/// VODKA: a DualSense's battery from one of its input reports, as
/// `(level, charging)`: the low half of byte 53 of report `0x01` over USB,
/// byte 54 of report `0x31` over Bluetooth, is the level (0 to 10), the high
/// half the charging state (0 on battery, 1 charging, 2 full). `None` for
/// anything else.
pub(super) fn battery(pad: Sony, report: &[u8], bluetooth: bool) -> Option<(u8, u8)> {
    let at = match (pad, report.first(), bluetooth) {
        (Sony::DualSense, Some(0x01), false) => 53,
        (Sony::DualSense, Some(0x31), true) => 54,
        _ => return None,
    };
    report.get(at).map(|status| (status & 0x0F, status >> 4))
}

#[cfg(windows)]
pub(super) use host::{hid_paths, pads_into, rumble, stop_rumble, watch};
#[cfg(test)]
pub(super) use host::watching;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Auto,
    Both,
    Native,
}

fn parse_dualsense_mode(raw: Option<&str>) -> Mode {
    let Some(val) = raw.map(str::trim) else {
        return Mode::Auto;
    };
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return Mode::Off;
    }
    if val == "1" {
        return Mode::Both;
    }
    if val.eq_ignore_ascii_case("native") {
        return Mode::Native;
    }
    Mode::Auto
}

/// `LARP_DUALSENSE`, named before the DualShock 4 was read and kept for
/// both: 0 disables HID, 1 combines it with host pads, native prefers
/// reporting HID pads exclusively. Auto allows HID beside idle host pads
/// and defers to nearby host button and trigger changes. SDL PlayStation pads
/// always prevent a second reading over HID.
#[cfg(windows)]
pub(super) fn mode() -> Mode {
    static MODE: std::sync::LazyLock<Mode> = std::sync::LazyLock::new(|| {
        parse_dualsense_mode(std::env::var("LARP_DUALSENSE").ok().as_deref())
    });
    *MODE
}

/// Whether PlayStation capacitive touchpad world-map navigation should keep
/// the `mapmouse` map camera hooks installed even under `LARP_CONTROLS=pad`.
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(crate) fn touchpad_map_enabled() -> bool {
    #[cfg(windows)]
    {
        mode() != Mode::Off && super::touchpad::mode().map_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether a PlayStation pad (DualSense, DualSense Edge or DualShock 4) is
/// connected, read from the HID device paths alone, without opening one:
/// the runner draws PlayStation prompts at the start when it is (unless
/// `LARP_PROMPTS=xbox`).
/// None with `LARP_DUALSENSE=0`, which reads no PlayStation pad.
/// [`present`] for the runner (VODKA's name for it).
#[cfg(windows)]
pub fn connected() -> bool {
    present()
}

#[cfg(windows)]
pub(super) fn present() -> bool {
    mode() != Mode::Off && hid_paths().iter().any(|path| in_path(&String::from_utf16_lossy(path)).is_some())
}

/// The PlayStation pad a HID device path names by its vendor and product
/// id: `vid_054c&pid_0ce6` on USB, `vid&0002054c_pid&0ce6` on Bluetooth.
pub(super) fn in_path(path: &str) -> Option<Sony> {
    let path = path.to_ascii_lowercase();
    let hex = |key: &str| -> Option<u16> {
        let at = path.find(key)? + key.len();
        u16::from_str_radix(path.get(at..at + 4)?, 16).ok()
    };
    let vendor = hex("vid_").or_else(|| hex("vid&0002"))?;
    let product = hex("pid_").or_else(|| hex("pid&"))?;
    Sony::of(vendor, product)
}

/// In Both mode retain HID slot assignments unless claimed by XInput.
#[cfg(test)]
fn slots(
    mut xinput: [Option<PadState>; super::PADS],
    assigned: &mut [Option<u64>; super::PADS],
    hid: impl FnOnce() -> Vec<(u64, PadState)>,
) -> [Option<PadState>; super::PADS] {
    let pads = hid();
    for (slot, owner) in xinput.iter_mut().zip(assigned.iter_mut()) {
        if slot.is_none()
            && let Some((_, state)) = pads.iter().find(|(id, _)| Some(*id) == *owner)
        {
            *slot = Some(*state);
        } else {
            *owner = None;
        }
    }
    for (id, state) in pads {
        if assigned.contains(&Some(id)) {
            continue;
        }
        let Some(slot) = xinput.iter().position(Option::is_none) else {
            break;
        };
        xinput[slot] = Some(state);
        assigned[slot] = Some(id);
    }
    xinput
}

#[cfg(windows)]
mod host {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
        HidD_GetSerialNumberString, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, ERROR_INVALID_USER_BUFFER, ERROR_IO_PENDING,
        GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;

    use super::super::Motors;
    use super::{
        AudioPath, CONNECTED_NOW, DONGLE, PadState, RELEASING, SONY, Sony, Triggers,
        apply_split_click, audio_path, battery, clear_effects, dongle_empty, effect_off, enabled,
        headphones_in, lightbar, mac, parse, raw_clicks, release_report,
        resolve_trigger_transition, rumble_report_with_lightbar, serial_mac, sync_active_hooks,
        triggers, with_audio_path,
    };

    /// How often to look for newly connected pads.
    const SCAN: Duration = Duration::from_secs(2);

    /// A pad in full-report mode sends reports all the time (hundreds a
    /// second); this long without one and we ask it whether it is still
    /// there. Over Bluetooth Windows can keep the device after the pad is
    /// switched off or out of range, and a read then waits for ever.
    const QUIET_MS: u32 = 500;

    /// The longest a reader waits for a rumble report to go out before it
    /// gives up on it and reads on.
    const WRITE_MS: u32 = 100;

    /// VODKA: the longest a Bluetooth reader waits for the haptics writer's
    /// report to go out before its own (`BtShared::try_turn`).
    const TURN_WAIT: Duration = Duration::from_millis(30);

    /// VODKA: input silent this long while the Bluetooth stream writes: the
    /// link cannot carry both, and the stream stops for the connection.
    const STALL_MS: u32 = 150;

    /// VODKA: [`super::LinkCheck::MIN_RATE`], or `LARP_DS_BT_MIN_RATE`.
    fn min_link_rate() -> f64 {
        static RATE: std::sync::LazyLock<f64> = std::sync::LazyLock::new(|| {
            std::env::var("LARP_DS_BT_MIN_RATE")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|rate| rate.is_finite() && *rate >= 0.0)
                .unwrap_or(super::LinkCheck::MIN_RATE)
        });
        *RATE
    }

    /// What a Bluetooth DualSense's reader and its haptics writer
    /// ([`bt_haptics_writer`]) share.
    struct BtShared {
        /// The 4-bit sequence of the pad's output reports, `0x31` and `0x32`.
        seq: std::sync::atomic::AtomicU8,
        /// VODKA: held by both threads from taking a sequence number until
        /// the report that carries it went out (see [`BtShared::turn`]).
        writing: std::sync::Mutex<()>,
        /// The motor speeds the title wants, low in the high half.
        rumble: std::sync::atomic::AtomicU32,
        stop: std::sync::atomic::AtomicBool,
        /// This connection's id for the stream (`haptics::bt_plays`).
        id: u64,
        /// VODKA: when the last output report went out, as milliseconds
        /// since `born` plus one (0: none yet), for the quiet-gap log line.
        born: Instant,
        wrote_at: std::sync::atomic::AtomicU64,
        /// VODKA: the link passed its check ([`LinkCheck`]): the stream may
        /// play. Until then, and once `gave_up` is set, the pad keeps its own
        /// rumble in the reader's reports, as before the stream was ported.
        ready: std::sync::atomic::AtomicBool,
        /// VODKA: this connection's link could not carry the stream (too
        /// slow at connect, or input stalled while it played).
        gave_up: std::sync::atomic::AtomicBool,
    }

    impl BtShared {
        fn new(id: u64) -> Self {
            Self {
                seq: Default::default(),
                writing: std::sync::Mutex::new(()),
                rumble: Default::default(),
                stop: Default::default(),
                id,
                born: Instant::now(),
                wrote_at: Default::default(),
                ready: Default::default(),
                gave_up: Default::default(),
            }
        }

        /// Whether the stream may play on this connection now.
        fn streams(&self) -> bool {
            self.ready.load(Ordering::Acquire) && !self.gave_up.load(Ordering::Acquire)
        }

        fn next_seq(&self) -> u8 {
            self.seq.fetch_add(1, Ordering::AcqRel) & 0x0F
        }

        /// VODKA: the turn to write one output report. The reader (`0x31`)
        /// and the writer (`0x32`) share the handle and the sequence; taking
        /// the number and writing the report under one lock sends the pad
        /// one report at a time, in sequence order (upstream #3351 let the
        /// two threads interleave, so a `0x31` could overtake a `0x32` with
        /// a later number).
        fn turn(&self) -> std::sync::MutexGuard<'_, ()> {
            self.writing.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// [`BtShared::turn`] for the reader: it waits at most [`TURN_WAIT`]
        /// for a `0x32` in flight and then gives up (`None`; the report
        /// waits for the next pass), so a slow stream write never holds the
        /// pad's input reads up for long.
        fn try_turn(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
            let asked = Instant::now();
            loop {
                match self.writing.try_lock() {
                    Ok(guard) => return Some(guard),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        return Some(poisoned.into_inner());
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if asked.elapsed() >= TURN_WAIT {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }

        /// Notes that an output report just went out (or gave up).
        fn wrote(&self) {
            let ms = u64::try_from(self.born.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
            self.wrote_at.store(ms + 1, Ordering::Relaxed);
        }

        /// Milliseconds since the last output report, `None` before the first.
        fn since_write_ms(&self) -> Option<u64> {
            let at = self.wrote_at.load(Ordering::Relaxed).checked_sub(1)?;
            let now = u64::try_from(self.born.elapsed().as_millis()).unwrap_or(u64::MAX);
            Some(now.saturating_sub(at))
        }
    }

    /// VODKA: the stream's slot after the one at `next`. When `now` is
    /// already past it (a write that waited), the slot is one period after
    /// `now` instead, so a late stream goes on at its pace rather than
    /// catching up with reports back to back (upstream sent up to four in a
    /// row). `true` when it was late.
    pub(super) fn next_slot(next: Instant, now: Instant, period: Duration) -> (Instant, bool) {
        let following = next + period;
        if now >= following {
            (now + period, true)
        } else {
            (following, false)
        }
    }

    /// VODKA: how a Bluetooth pad's input reports arrive, for the log: when
    /// the last one came, and this window's count, longest gap and the gaps
    /// a player would feel.
    struct InputWatch {
        last: Instant,
        since: Instant,
        reports: u32,
        longest: Duration,
        over_50ms: u32,
        over_100ms: u32,
        battery: Option<(u8, u8)>,
        /// The reader's own longest output write (its wait for the turn
        /// included): a gap this long can be the reader's, not the pad's.
        writing: Duration,
        /// Output reports the reader put off for a `0x32` in flight.
        put_off: u32,
    }

    impl InputWatch {
        /// How often the window is logged (with `LARP_HAPTICS_LOG`).
        const WINDOW: Duration = Duration::from_secs(5);

        fn new(now: Instant) -> Self {
            Self {
                last: now,
                since: now,
                reports: 0,
                longest: Duration::ZERO,
                over_50ms: 0,
                over_100ms: 0,
                battery: None,
                writing: Duration::ZERO,
                put_off: 0,
            }
        }

        fn report(&mut self, now: Instant, battery: Option<(u8, u8)>) {
            let gap = now.saturating_duration_since(self.last);
            self.last = now;
            self.reports = self.reports.saturating_add(1);
            self.longest = self.longest.max(gap);
            if gap > Duration::from_millis(50) {
                self.over_50ms = self.over_50ms.saturating_add(1);
            }
            if gap > Duration::from_millis(100) {
                self.over_100ms = self.over_100ms.saturating_add(1);
            }
            if battery.is_some() {
                self.battery = battery;
            }
        }

        fn wrote(&mut self, took: Duration) {
            self.writing = self.writing.max(took);
        }

        fn put_off(&mut self) {
            self.put_off = self.put_off.saturating_add(1);
        }

        /// Logs and restarts the window once it is [`Self::WINDOW`] old.
        fn log_window(&mut self, now: Instant, stream: Option<&BtShared>) {
            let span = now.saturating_duration_since(self.since);
            if span < Self::WINDOW {
                return;
            }
            let (level, charging) = self.battery.unwrap_or((0xFF, 0xFF));
            tracing::info!(
                reports_per_s = (f64::from(self.reports) / span.as_secs_f64()).round(),
                longest_gap_ms = self.longest.as_millis() as u64,
                gaps_over_50ms = self.over_50ms,
                gaps_over_100ms = self.over_100ms,
                reader_longest_write_ms = self.writing.as_millis() as u64,
                reader_put_off = self.put_off,
                battery_of_10 = level,
                charging,
                output_wrote_ms_ago = stream.and_then(BtShared::since_write_ms),
                "PlayStation pad over Bluetooth: input in the last 5 s"
            );
            *self = Self {
                last: self.last,
                battery: self.battery,
                ..Self::new(now)
            };
        }
    }

    /// Streams the title's haptic sounds, and its rumble on the actuators, to
    /// a DualSense on Bluetooth as reports `0x32` (`super::super::bt_haptics`),
    /// one every 21.33 ms while there is something to play, until the reader
    /// stops it. `handle` stays open until then.
    fn bt_haptics_writer(handle: usize, output_len: usize, shared: std::sync::Arc<BtShared>) {
        use super::super::{bt_haptics as bt, haptics};
        let handle = handle as HANDLE;
        // SAFETY: an unnamed manual-reset event; no security attributes.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return;
        }
        haptics::bt_attach();
        let mut source = vec![[0f32; 2]; bt::SOURCE_FRAMES];
        let mut decimator = bt::Decimator::new();
        let mut synth = bt::RumbleSynth::new();
        let mut mixed = [[0f32; 2]; bt::REPORT_FRAMES];
        let mut frames = [[0i8; 2]; bt::REPORT_FRAMES];
        let mut out = vec![0u8; output_len.max(bt::REPORT_LEN)];
        // VODKA: `LARP_DS_BT_SHORT=1` writes each 0x32 at its own 142 bytes
        // instead of padded to the longest output report (547 over
        // Bluetooth), in case the padding goes over the air; back to padded
        // if the driver refuses the short write.
        let mut short = super::env_flag("LARP_DS_BT_SHORT");
        let period = Duration::from_nanos(bt::PERIOD_NS);
        let mut next = Instant::now();
        // Reports since the last sound: the stream starts paused.
        let mut quiet = bt::TAIL_REPORTS;
        let mut counter = 0u8;
        let (mut sent, mut failed) = (0u64, 0u64);
        let mut announced = false;
        // VODKA: how long writes and the wait for the turn take, and how
        // often the beat was late, for the stop line and (with
        // LARP_HAPTICS_LOG) every 5 s.
        let mut total = StreamStats::new(Instant::now());
        let mut window = StreamStats::new(Instant::now());
        while !shared.stop.load(Ordering::Acquire) && !RELEASING.load(Ordering::Acquire) {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            let was_late;
            (next, was_late) = next_slot(next, Instant::now(), period);
            if was_late {
                total.late += 1;
                window.late += 1;
            }
            if haptics::log_enabled() && window.since.elapsed() >= Duration::from_secs(5) {
                if window.reports > 0 {
                    tracing::info!(
                        reports = window.reports,
                        average_write_ms = window.average_write_ms(),
                        slowest_write_ms = window.slowest_write.as_secs_f64() * 1000.0,
                        slowest_turn_wait_ms = window.slowest_wait.as_secs_f64() * 1000.0,
                        late = window.late,
                        "haptics: Bluetooth stream in the last 5 s"
                    );
                }
                window = StreamStats::new(Instant::now());
            }
            if !shared.streams() || !haptics::bt_plays(shared.id) {
                // The reader sends the rumble in its own reports meanwhile.
                quiet = bt::TAIL_REPORTS;
                synth = bt::RumbleSynth::new();
                continue;
            }
            let got = haptics::bt_take(&mut source);
            source[got..].fill([0.0; 2]);
            let gain = haptics::bt_gain();
            let rumble = shared.rumble.load(Ordering::Relaxed);
            let (low, high) = ((rumble >> 16) as u16, rumble as u16);
            let mut at = 0;
            for frame in &source {
                let shaped = [frame[0] * gain, frame[1] * gain];
                if let Some([left, right]) = decimator.push(shaped) {
                    let [heavy, light] = synth.next(low, high);
                    mixed[at] = [bt::soft_clip(left + heavy), bt::soft_clip(right + light)];
                    at += 1;
                }
            }
            debug_assert_eq!(at, bt::REPORT_FRAMES);
            if bt::audible(&mixed) || synth.sounding() {
                quiet = 0;
            } else if quiet < bt::TAIL_REPORTS {
                quiet += 1;
            } else {
                continue;
            }
            for (f, m) in frames.iter_mut().zip(&mixed) {
                *f = [bt::to_s8(m[0]), bt::to_s8(m[1])];
            }
            let asked = Instant::now();
            let turn = shared.turn();
            let waited = asked.elapsed();
            let report = bt::report(shared.next_seq(), counter, &frames);
            counter = counter.wrapping_add(bt::BLOCKS as u8);
            out[..bt::REPORT_LEN].copy_from_slice(&report);
            let len = if short { bt::REPORT_LEN } else { out.len() };
            let started = Instant::now();
            let result = write_or_error(handle, event, &out[..len]);
            let took = started.elapsed();
            shared.wrote();
            drop(turn);
            total.note(waited, took);
            window.note(waited, took);
            // A write that ran into the next slot leaves the pad at least
            // half a period before the next report all the same.
            next = next.max(Instant::now() + period / 2);
            match result {
                Ok(()) => {
                    sent += 1;
                    if !announced {
                        announced = true;
                        tracing::info!(
                            bytes = len,
                            "haptics: streaming to a DualSense over Bluetooth (report 0x32, 3 kHz)"
                        );
                    }
                }
                Err(error)
                    if short
                        && matches!(error, ERROR_INVALID_USER_BUFFER | ERROR_INVALID_PARAMETER) =>
                {
                    // The driver wants the longest report's length: pad again.
                    short = false;
                    failed += 1;
                    tracing::info!(
                        error,
                        padded = out.len(),
                        "haptics: the pad's driver refused a 142-byte 0x32 (LARP_DS_BT_SHORT); padding it again"
                    );
                }
                Err(_) => failed += 1,
            }
        }
        haptics::bt_detach(shared.id);
        // SAFETY: ours, and no write uses it any more.
        unsafe { CloseHandle(event) };
        if announced || failed > 0 {
            tracing::info!(
                sent,
                failed,
                late = total.late,
                slowest_write_ms = total.slowest_write.as_secs_f64() * 1000.0,
                slowest_turn_wait_ms = total.slowest_wait.as_secs_f64() * 1000.0,
                "haptics: Bluetooth stream stopped"
            );
        }
    }

    /// VODKA: the Bluetooth stream's write times, for its log lines.
    struct StreamStats {
        since: Instant,
        reports: u32,
        writing: Duration,
        slowest_write: Duration,
        slowest_wait: Duration,
        late: u64,
    }

    impl StreamStats {
        fn new(since: Instant) -> Self {
            Self {
                since,
                reports: 0,
                writing: Duration::ZERO,
                slowest_write: Duration::ZERO,
                slowest_wait: Duration::ZERO,
                late: 0,
            }
        }

        fn note(&mut self, waited: Duration, took: Duration) {
            self.reports = self.reports.saturating_add(1);
            self.writing = self.writing.saturating_add(took);
            self.slowest_write = self.slowest_write.max(took);
            self.slowest_wait = self.slowest_wait.max(waited);
        }

        fn average_write_ms(&self) -> f64 {
            self.writing.as_secs_f64() * 1000.0 / f64::from(self.reports.max(1))
        }
    }

    struct Pad {
        /// This connection's: a pad that reconnects gets a new one.
        id: u64,
        /// The open HID handle (`HANDLE` as `usize`); valid while listed in [`PADS`].
        handle: usize,
        path: Vec<u16>,
        /// The pad's Bluetooth address, the same over USB and Bluetooth:
        /// one pad seen through both is opened once.
        mac: Option<[u8; 6]>,
        /// `None` until the first report, and while the pad is silent.
        state: Option<PadState>,
        /// Active virtual D-pad button pulse emitted by a touchpad swipe, merged
        /// on poll until its expiration so it never sticks if HID reports pause.
        touch_pulse: Option<(u32, Instant)>,
        /// The motor speeds (low, high) the title asked for last; the
        /// reader sends them when they change.
        rumble: Motors,
        /// Set by the reader once it leaves the read loop to send its final
        /// exit release report, so a retry cancel cannot abort that write.
        releasing: bool,
    }

    /// The open pads, in the order they were found.
    static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());
    /// Notified whenever a pad reader finishes releasing and leaves [`PADS`].
    static RELEASED: Condvar = Condvar::new();

    fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
        PADS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Paths found to be a pad already open over its other transport, with
    /// its address: not opened again on every scan (two feature reports
    /// and a log line each time) while that pad stays open.
    static TWINS: Mutex<Vec<(Vec<u16>, [u8; 6])>> = Mutex::new(Vec::new());

    fn fill_states_at(pads: &[Pad], now: Instant, out: &mut Vec<(u64, PadState)>) {
        out.clear();
        out.extend(pads.iter().filter_map(|pad| {
            let mut state = pad.state?;
            if let Some((buttons, expires)) = pad.touch_pulse
                && now < expires
            {
                state.buttons |= buttons;
            }
            Some((pad.id, state))
        }));
    }

    fn fill_states(pads: &[Pad], out: &mut Vec<(u64, PadState)>) {
        fill_states_at(pads, Instant::now(), out);
    }

    /// The thread looking for pads, started once.
    static STARTED: LazyLock<()> = LazyLock::new(|| {
        std::thread::spawn(|| {
            while !RELEASING.load(Ordering::Acquire) {
                scan();
                std::thread::sleep(SCAN);
            }
        });
    });

    /// Starts looking for pads before the first [`pads_into`]. The open pads
    /// carry the trigger effects, the light bar and the rumble, and tell the
    /// speaker's player a pad came.
    pub(in super::super) fn watch() {
        LazyLock::force(&STARTED);
    }

    /// Whether [`watch`] (or [`pads_into`]) has started looking.
    #[cfg(test)]
    pub(in super::super) fn watching() -> bool {
        LazyLock::get(&STARTED).is_some()
    }

    /// Fills `out` with the open pads' latest states and connection ids, oldest
    /// connection first, without the pads that are silent or yet to report;
    /// the first call starts looking for them.
    pub(in super::super) fn pads_into(out: &mut Vec<(u64, PadState)>) {
        watch();
        let pads = lock();
        fill_states(&pads, out)
    }

    /// Asks pad `id` (a connection id from [`pads_into`]) to run its motors at
    /// these speeds; its reader sends them with the next report. A pad that
    /// went away is ignored.
    pub(in super::super) fn rumble(id: u64, request: Motors) {
        if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
            pad.rumble = request;
        }
    }

    /// Stops rumble motors and releases DualSense adaptive triggers (`0x05`) on
    /// every open PlayStation pad before the process exits (#718, #875). Safe
    /// and idempotent when called repeatedly or before the PlayStation HID
    /// backend was ever initialized (does not start the scan thread). Cancels
    /// pending HID reads so each reader writes its release report immediately,
    /// and waits up to 250 ms for the writes to finish.
    pub(in super::super) fn stop_rumble() -> bool {
        RELEASING.store(true, Ordering::Release);
        CONNECTED_NOW.store(false, Ordering::Release);
        sync_active_hooks();
        clear_effects();
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut pads = lock();
        if pads.is_empty() {
            return false;
        }
        let cancel_waiting = |pads: &mut Vec<Pad>| {
            for pad in pads.iter_mut() {
                pad.rumble = Motors::default();
                if !pad.releasing {
                    // SAFETY: `pad.handle` stays open until `read` removes it from `PADS`.
                    unsafe { CancelIoEx(pad.handle as HANDLE, std::ptr::null()) };
                }
            }
        };
        cancel_waiting(&mut pads);
        while !pads.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let step = left.min(Duration::from_millis(50));
            let (guard, wait_result) = RELEASED
                .wait_timeout(pads, step)
                .unwrap_or_else(PoisonError::into_inner);
            pads = guard;
            if wait_result.timed_out() && !pads.is_empty() {
                // Covers a reader that entered `ReadFile` just after the first cancel.
                cancel_waiting(&mut pads);
            }
        }
        true
    }

    /// A pad was opened: the effects, the notch and the rumble curve turn
    /// on (`auto`), and the speaker's player looks for its audio. Whether a
    /// pad was open already.
    pub(super) fn on_pad_connected() -> bool {
        let was_connected = CONNECTED_NOW.swap(true, Ordering::AcqRel);
        sync_active_hooks();
        super::super::haptics::on_playstation_connected();
        was_connected
    }

    /// Removes pad `id` from [`PADS`], updates [`CONNECTED_NOW`], wakes any
    /// waiting [`stop_rumble`] call, and deactivates PS5-only hooks when no
    /// PlayStation pad remains connected.
    pub(super) fn on_pad_disconnected(id: u64) {
        let any_open = {
            let mut pads = lock();
            pads.retain(|pad| pad.id != id);
            let any = !pads.is_empty();
            CONNECTED_NOW.store(any, Ordering::Release);
            RELEASED.notify_all();
            any
        };
        if !any_open {
            sync_active_hooks();
            if !enabled() {
                clear_effects();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn insert_test_pad(id: u64, releasing: bool) {
        lock().push(Pad {
            id,
            handle: 0,
            path: Vec::new(),
            mac: None,
            state: None,
            touch_pulse: None,
            rumble: super::super::Feedback::current().motors(0x8000, 0x4000),
            releasing,
        });
        CONNECTED_NOW.store(true, Ordering::Release);
        sync_active_hooks();
    }

    #[cfg(test)]
    #[test]
    fn fill_states_reuses_capacity_and_skips_silent_pads() {
        let state = PadState {
            buttons: 0x4,
            ..Default::default()
        };
        let pad = |id, state, touch_pulse| Pad {
            id,
            handle: 0,
            path: Vec::new(),
            mac: None,
            state,
            touch_pulse,
            rumble: Motors::default(),
            releasing: false,
        };
        let t0 = Instant::now();
        let pads = [
            pad(1, Some(state), Some((super::UP, t0 + Duration::from_millis(80)))),
            pad(2, None, Some((super::DOWN, t0 + Duration::from_millis(80)))),
        ];
        let mut out = Vec::with_capacity(2);
        out.push((99, PadState::default()));
        let pointer = out.as_ptr();
        let capacity = out.capacity();

        fill_states_at(&pads, t0 + Duration::from_millis(20), &mut out);
        assert_eq!(
            out,
            [(
                1,
                PadState {
                    buttons: 0x4 | super::UP,
                    ..Default::default()
                }
            )]
        );
        assert_eq!(out.capacity(), capacity);
        assert_eq!(out.as_ptr(), pointer);

        // Once expired, the swipe pulse stops merging automatically even without new HID reports.
        fill_states_at(&pads, t0 + Duration::from_millis(80), &mut out);
        assert_eq!(out, [(1, state)]);
    }

    #[cfg(test)]
    #[test]
    fn split_click_override_keeps_create_view_bit_when_both_held() {
        let mut only_touchpad = PadState {
            buttons: super::VIEW,
            ..Default::default()
        };
        apply_split_click(&mut only_touchpad, false);
        assert_eq!(only_touchpad.buttons, super::MENU);

        let mut with_create = PadState {
            buttons: super::VIEW,
            ..Default::default()
        };
        apply_split_click(&mut with_create, true);
        assert_eq!(with_create.buttons, super::VIEW | super::MENU);
    }

    /// Windows sizes each report buffer for its top-level HID collection.
    /// The calibration and pairing reports use the same feature buffer; an
    /// output report is written as long as `output`, 0 when the pad
    /// declares none (then it does not rumble).
    struct Reports {
        input: Vec<u8>,
        feature: Vec<u8>,
        output: usize,
    }

    impl Reports {
        fn for_device(handle: HANDLE) -> Option<Self> {
            let mut data = 0;
            // SAFETY: the device is open and the output is writable.
            if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
                return None;
            }
            let mut caps = HIDP_CAPS::default();
            // SAFETY: `data` was obtained above and is released after its last use.
            let status = unsafe { HidP_GetCaps(data, &mut caps) };
            unsafe { HidD_FreePreparsedData(data) };
            if status != HIDP_STATUS_SUCCESS
                || caps.InputReportByteLength == 0
                || caps.FeatureReportByteLength == 0
            {
                return None;
            }
            Some(Self {
                input: vec![0; usize::from(caps.InputReportByteLength)],
                feature: vec![0; usize::from(caps.FeatureReportByteLength)],
                output: usize::from(caps.OutputReportByteLength),
            })
        }
    }

    /// Feature report `id` into `buffer` (its first byte), `false` when the
    /// pad did not answer. A round trip to the pad, so over Bluetooth it also
    /// tells whether the pad is still there.
    fn feature(handle: HANDLE, id: u8, buffer: &mut [u8]) -> bool {
        buffer.fill(0);
        buffer[0] = id;
        // SAFETY: the buffer is as long as we say.
        unsafe { HidD_GetFeature(handle, buffer.as_mut_ptr().cast(), buffer.len() as u32) }
    }

    /// Asks for the calibration report: it switches a pad on Bluetooth to
    /// full reports (DualSense 0x31, DualShock 4 0x11), again after it
    /// reconnected; over USB it changes nothing. `false` when the pad did
    /// not answer.
    fn full_reports(handle: HANDLE, pad: Sony, buffer: &mut [u8]) -> bool {
        feature(handle, pad.full_reports_feature(), buffer)
    }

    /// The pad's Bluetooth address, `None` when it does not tell: from its
    /// pairing report, or for a DualShock 4 on Bluetooth (no pairing report
    /// there) from the serial number Windows gives the device.
    fn address(handle: HANDLE, pad: Sony, bluetooth: bool, buffer: &mut [u8]) -> Option<[u8; 6]> {
        if pad == Sony::DualShock4 && bluetooth {
            let mut serial = [0u16; 128];
            // SAFETY: the buffer is as long as we say, in bytes.
            let ok = unsafe {
                HidD_GetSerialNumberString(
                    handle,
                    serial.as_mut_ptr().cast(),
                    size_of_val(&serial) as u32,
                )
            };
            let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
            return ok
                .then(|| serial_mac(&String::from_utf16_lossy(&serial[..end])))
                .flatten();
        }
        feature(handle, pad.pairing_feature(), buffer)
            .then(|| mac(buffer))
            .flatten()
    }

    /// Writes one output report, waiting at most [`WRITE_MS`] for it;
    /// `false` when it did not go out (the reader then notices a pad that
    /// went away on its own).
    fn write(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
        write_or_error(handle, event, report).is_ok()
    }

    /// [`write`], with the Win32 error when the report did not go out:
    /// `WriteFile`'s own when the driver refused it at once, `WAIT_TIMEOUT`
    /// when it waited [`WRITE_MS`], or the write's when it failed later.
    fn write_or_error(handle: HANDLE, event: HANDLE, report: &[u8]) -> Result<(), u32> {
        // SAFETY: plain data; only the event is set.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        let mut put = 0;
        // SAFETY: the report and `overlapped` outlive the write: every way
        // out below waits for it to end first.
        let started = unsafe {
            WriteFile(
                handle,
                report.as_ptr(),
                report.len() as u32,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        if started == 0 {
            // SAFETY: plain query, right after the call.
            let error = unsafe { GetLastError() };
            if error != ERROR_IO_PENDING {
                return Err(error);
            }
        }
        // SAFETY: the write started above.
        if unsafe { GetOverlappedResultEx(handle, &overlapped, &mut put, WRITE_MS, 0) } != 0 {
            return Ok(());
        }
        // SAFETY: plain query, right after the wait.
        let error = unsafe { GetLastError() };
        // SAFETY: cancel the write and wait for it to end, so nothing reads
        // the report once we return.
        unsafe {
            CancelIoEx(handle, &overlapped);
            GetOverlappedResult(handle, &overlapped, &mut put, 1);
        }
        Err(error)
    }

    /// Opens the pads not open yet, each with a reader thread.
    fn scan() {
        if RELEASING.load(Ordering::Acquire) {
            return;
        }
        let paths = hid_paths();
        {
            let pads = lock();
            // A twin whose pad went away is opened again: over USB, say,
            // after the Bluetooth link dropped with the cable still in.
            TWINS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(path, mac)| {
                    paths.contains(path) && pads.iter().any(|pad| pad.mac == Some(*mac))
                });
        }
        for path in paths {
            if RELEASING.load(Ordering::Acquire) {
                return;
            }
            // Cheap filter before opening anything: Sony's vendor id is in
            // the path, as `vid_054c` (USB) or `vid&0002054c` (Bluetooth).
            let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
            if !lower.contains("054c") {
                continue;
            }
            if lock().iter().any(|pad| pad.path == path)
                || TWINS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|(twin, _)| *twin == path)
            {
                continue;
            }
            // SDL has these pads, or will at its next look: a second writer
            // would fight it, and take the speaker's sounds off the TV.
            if super::super::sdl::takes_ps_pads() {
                continue;
            }
            let Some((handle, mut reports, pad, dongle)) = open(&path) else {
                continue;
            };
            // The Bluetooth HID service in the path; reports longer than USB's
            // 64 bytes are Bluetooth's too.
            let bluetooth = lower.contains("{00001124-") || reports.input.len() > 64;
            let link = Link {
                pad,
                dongle,
                bluetooth,
            };
            let name = pad.name();
            // A paired pad that is switched off can still be listed over
            // Bluetooth, and the DualShock 4 adapter without a pad: it does
            // not answer.
            if !full_reports(handle, pad, &mut reports.feature) {
                tracing::debug!(path = %lower, pad = name, "PlayStation pad listed but not answering");
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            }
            let mac = address(handle, pad, bluetooth, &mut reports.feature);
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let raw = handle as usize;
            let id = {
                let mut pads = lock();
                if RELEASING.load(Ordering::Acquire) {
                    None
                } else {
                    let twin = mac.is_some() && pads.iter().any(|pad| pad.mac == mac);
                    (!twin).then(|| {
                        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                        pads.push(Pad {
                            id,
                            handle: raw,
                            path: path.clone(),
                            mac,
                            state: None,
                            touch_pulse: None,
                            rumble: Motors::default(),
                            releasing: false,
                        });
                        id
                    })
                }
            };
            let Some(id) = id else {
                if !RELEASING.load(Ordering::Acquire) {
                    tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad already open over the other transport");
                    if let Some(mac) = mac {
                        TWINS
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((path, mac));
                    }
                }
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            };
            tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad connected");
            let was_connected = on_pad_connected();
            if !was_connected && enabled() {
                tracing::info!(
                    "PlayStation pad active: DualSense adaptive triggers, light bar, R2 notch, and PS5 rumble curve enabled"
                );
            }
            if let Err(error) = std::thread::Builder::new()
                .name("PlayStation pad reader".into())
                .spawn(move || read(raw as HANDLE, id, link, reports))
            {
                on_pad_disconnected(id);
                // SAFETY: just opened, and no reader has it.
                unsafe { CloseHandle(handle) };
                tracing::warn!(%error, "could not start a PlayStation pad reader");
            }
        }
        // If a paired-but-asleep Bluetooth pad was listed at startup without
        // answering, keep `CONNECTED_NOW` synced to actually open pads so Xbox
        // controllers keep their stock rumble curve while no PS pad is awake.
        // One that SDL has open is awake too.
        let any_open = !lock().is_empty() || super::super::sdl::has_ps_pad();
        if CONNECTED_NOW.swap(any_open, Ordering::AcqRel) != any_open {
            sync_active_hooks();
        }
    }

    /// What a reader needs to know about its pad.
    #[derive(Clone, Copy)]
    struct Link {
        pad: Sony,
        /// The DualShock 4 adapter, which reports while no pad is paired.
        dongle: bool,
        bluetooth: bool,
    }

    /// Reads reports until the pad goes away, then forgets it. Between
    /// reports it sends the pad the motor speeds the title asked for, when
    /// they changed: here rather than on the title's thread, which a write
    /// to a pad that went quiet would hold up.
    fn read(handle: HANDLE, id: u64, link: Link, mut reports: Reports) {
        let Link {
            pad: kind,
            dongle,
            bluetooth,
        } = link;
        // Sets the state (and optional touchpad pulse update), returning the
        // motor speeds the title wants.
        let set = |state: Option<PadState>, pulse: Option<Option<(u32, Instant)>>| {
            lock().iter_mut().find(|pad| pad.id == id).map(|pad| {
                pad.state = state;
                if let Some(pulse) = pulse {
                    pad.touch_pulse = pulse;
                }
                pad.rumble
            })
        };
        let touchpad_mode = super::super::touchpad::mode();
        let mut touchpad = super::super::touchpad::TouchpadTracker::new();
        // SAFETY: unnamed manual-reset events; no security attributes.
        let (event, wrote) = unsafe {
            (
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            )
        };
        // The speeds and effects the pad was sent last (a new connection's
        // motors are still) and the ones the title wants.
        let mut sent = (0, 0);
        let mut request = Motors::default();
        // A pad keeps the last trigger effect it was sent (a run that ended,
        // or crashed, with one set leaves it stiff); as if one were set, so
        // the first report releases both triggers.
        let mut sent_triggers = Triggers {
            left: [0xFF; 11],
            right: [0xFF; 11],
        };
        let mut sent_lightbar: Option<[u8; 3]> = None;
        let mut sent_audio_haptics = false;
        let mut sent_fused = Motors::default();
        let rumble_v2 = super::env_flag("LARP_DS_RUMBLE_V2");
        // Where a wired DualSense plays USB channels 1 and 2: the jack, the
        // pad's own default, until a report selects the speaker; and whether
        // headphones are in it (from its input reports).
        let mut sent_path = AudioPath::Jack;
        let mut headphones = false;
        let wired_dualsense = kind == Sony::DualSense && !bluetooth;
        let _speaker = wired_dualsense.then(super::super::haptics::speaker_reader);
        let mut write_failed = false;
        // A DualSense on Bluetooth gets the haptic sounds as reports of their
        // own (no audio endpoint there), with the rumble mixed in.
        let bt = (kind == Sony::DualSense
            && bluetooth
            && reports.output >= super::super::bt_haptics::REPORT_LEN
            && !wrote.is_null()
            && super::super::haptics::is_hooked()
            // VODKA: `LARP_DS_BT_HAPTICS=0` leaves the pad on its own rumble.
            && super::super::haptics::bt_allowed())
        .then(|| std::sync::Arc::new(BtShared::new(super::super::haptics::bt_id())));
        let bt_thread = bt.as_ref().and_then(|shared| {
            let (shared, raw, len) = (shared.clone(), handle as usize, reports.output);
            std::thread::Builder::new()
                .name("DualSense Bluetooth haptics".into())
                .spawn(move || bt_haptics_writer(raw, len, shared))
                .map_err(|error| tracing::warn!(%error, "could not start the DualSense Bluetooth haptics writer"))
                .ok()
        });
        let bt = if bt_thread.is_some() { bt } else { None };
        // VODKA: Bluetooth input health for the log (quiet gaps always,
        // the 5-second window with LARP_HAPTICS_LOG).
        let mut input = InputWatch::new(Instant::now());
        // VODKA: the link's check, until it decided (BtShared::ready).
        let mut link = bt.as_ref().map(|_| super::LinkCheck::new());
        // Whether the pad's reports leave the actuators to the stream now
        // (VODKA: only once the link passed its check, and while it keeps up).
        let audio = || {
            bt.as_deref()
                .filter(|s| s.streams() && super::super::haptics::bt_plays(s.id))
        };
        let mut sent_audio = false;
        // Clear any leftover adaptive-trigger resistance from a previous
        // session before the title sets new effects (#1285).
        release_adaptive_triggers(handle, wrote, kind, bluetooth, reports.output, audio());
        let why = 'pad: loop {
            if RELEASING.load(Ordering::Acquire) {
                break 'pad "exiting";
            }
            if event.is_null() {
                break 'pad "no event";
            }
            let wanted = request.speeds();
            let usb_haptics = wired_dualsense
                && super::super::haptics::is_streaming()
                && super::super::haptics::one_wired_reader();
            // The stream plays this pad's rumble then (#1909).
            let fused = if usb_haptics { request } else { Motors::default() };
            if fused != sent_fused {
                super::super::haptics::set_rumble(fused);
                sent_fused = fused;
            }
            let wanted_triggers = triggers();
            let lightbar = lightbar();
            let need_lightbar = lightbar.is_some() && lightbar != sent_lightbar;
            let streaming = audio();
            if let Some(shared) = &bt {
                shared
                    .rumble
                    .store((u32::from(wanted.0) << 16) | u32::from(wanted.1), Ordering::Relaxed);
            }
            // While a stream plays the rumble (USB audio haptics, #1909, or
            // the Bluetooth stream, #3351), a new speed needs no report.
            let need_rumble = !usb_haptics && streaming.is_none() && wanted != sent;
            let need_mode_switch = usb_haptics != sent_audio_haptics;
            let wanted_path = if wired_dualsense {
                audio_path(super::super::haptics::speaker_live(), headphones)
            } else {
                AudioPath::Jack
            };
            let need_path = wanted_path != sent_path;
            let need_report = (need_rumble
                || wanted_triggers != sent_triggers
                || need_lightbar
                || need_mode_switch
                || streaming.is_some() != sent_audio
                || need_path)
                && reports.output > 0
                && !wrote.is_null();
            // VODKA: over Bluetooth, the turn with the haptics writer first
            // (BtShared::try_turn). Without it within TURN_WAIT the report
            // waits for the next pass, and nothing is marked sent.
            let writing = Instant::now();
            let turn = match bt.as_deref() {
                Some(shared) if need_report => match shared.try_turn() {
                    Some(guard) => Some(Some(guard)),
                    None => {
                        input.put_off();
                        Some(None)
                    }
                },
                _ => None,
            };
            if need_report && !matches!(turn, Some(None)) {
                let outgoing_triggers = resolve_trigger_transition(sent_triggers, wanted_triggers);
                sent = if usb_haptics { (0, 0) } else { wanted };
                sent_triggers = wanted_triggers;
                sent_lightbar = lightbar;
                if need_mode_switch {
                    // VODKA: says which path owns the actuators, for hardware
                    // checks (the F10 menu has no DualSense rows to show it).
                    tracing::info!(
                        pad = kind.name(),
                        audio_haptics = usb_haptics,
                        rumble_v2,
                        "PlayStation pad: {}",
                        if usb_haptics {
                            "USB audio haptics owns the actuators; HID rumble flags cleared, title rumble goes to the haptics stream at LARP_HAPTICS_RUMBLE_MIX (0: none)"
                        } else {
                            "HID rumble again (USB audio haptics stopped)"
                        }
                    );
                }
                sent_audio_haptics = usb_haptics;
                sent_audio = streaming.is_some();
                let mut report = super::rumble_report_with_options(
                    kind,
                    bluetooth,
                    reports.output,
                    wanted.0,
                    wanted.1,
                    outgoing_triggers,
                    super::DualSenseOutput {
                        lightbar,
                        // Either stream owns the actuators: no rumble bits at
                        // all, LARP_DS_RUMBLE_V2's valid_flag2 0x04 included
                        // (`for_audio_haptics` clears only valid_flag0's).
                        audio_haptics_active: usb_haptics || streaming.is_some(),
                        rumble_v2,
                    },
                );
                if need_path {
                    with_audio_path(&mut report, kind, bluetooth, wanted_path);
                    sent_path = wanted_path;
                    tracing::info!(
                        speaker = wanted_path == AudioPath::Speaker,
                        headphones,
                        "PlayStation pad audio: channels 1 and 2 to the {}",
                        match wanted_path {
                            AudioPath::Speaker => "speaker",
                            AudioPath::Jack => "headphone jack",
                        }
                    );
                }
                // VODKA: in turn with the Bluetooth writer (taken above).
                let went = if let Some(shared) = bt.as_deref() {
                    if streaming.is_some() {
                        super::super::bt_haptics::for_audio_haptics(&mut report, shared.next_seq());
                    }
                    let went = write(handle, wrote, &report);
                    shared.wrote();
                    went
                } else {
                    write(handle, wrote, &report)
                };
                drop(turn);
                if bluetooth {
                    input.wrote(writing.elapsed());
                }
                if !went && !write_failed && !RELEASING.load(Ordering::Acquire) {
                    write_failed = true;
                    tracing::info!(
                        pad = kind.name(),
                        bluetooth,
                        "a PlayStation pad rumble report did not go out"
                    );
                }
            }
            if RELEASING.load(Ordering::Acquire) {
                break 'pad "exiting";
            }
            // SAFETY: plain data; only the event is set.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut got = 0;
            // SAFETY: the buffer and `overlapped` outlive the read: every way
            // out below waits for it to end first.
            let started = unsafe {
                ReadFile(
                    handle,
                    reports.input.as_mut_ptr(),
                    reports.input.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                break 'pad if RELEASING.load(Ordering::Acquire) {
                    "exiting"
                } else {
                    "read failed"
                };
            }
            loop {
                // VODKA: while the Bluetooth stream may play, wake after
                // STALL_MS of silence as well, to stop a stream the link
                // cannot carry before the player loses the controls.
                let guarding = bt.as_deref().is_some_and(BtShared::streams);
                let wait = if guarding { STALL_MS } else { QUIET_MS };
                // SAFETY: the read started above.
                let done = unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, wait, 0) };
                if done != 0 {
                    if got == 0 {
                        break 'pad "read nothing";
                    }
                    break;
                }
                // SAFETY: plain query.
                if unsafe { GetLastError() } != WAIT_TIMEOUT {
                    break 'pad if RELEASING.load(Ordering::Acquire) {
                        "exiting"
                    } else {
                        "read failed"
                    };
                }
                if RELEASING.load(Ordering::Acquire) {
                    // SAFETY: cancel the read and wait for it to end before leaving.
                    unsafe {
                        CancelIoEx(handle, &overlapped);
                        GetOverlappedResult(handle, &overlapped, &mut got, 1);
                    }
                    break 'pad "exiting";
                }
                if guarding {
                    let silent = input.last.elapsed();
                    if let Some(shared) = bt.as_deref()
                        && shared.since_write_ms().is_some_and(|ms| ms < 300)
                    {
                        shared.gave_up.store(true, Ordering::Release);
                        tracing::info!(
                            silent_ms = silent.as_millis() as u64,
                            "PlayStation pad over Bluetooth: its input stalled while the HD haptics stream played; this connection goes back to the pad's own rumble"
                        );
                    }
                    if silent < Duration::from_millis(QUIET_MS.into()) {
                        continue;
                    }
                }
                // Silent: whatever was held is not held any more, and the
                // pad may be gone without the read failing.
                touchpad.reset();
                set(None, Some(None));
                let asked = Instant::now();
                let answered = full_reports(handle, kind, &mut reports.feature);
                if bluetooth {
                    // VODKA: every silence a player feels, for Bluetooth
                    // checks (the pad sends hundreds of reports a second).
                    // SAFETY: plain query, right after the failed call.
                    let error = if answered { 0 } else { unsafe { GetLastError() } };
                    let (level, charging) = input.battery.unwrap_or((0xFF, 0xFF));
                    tracing::info!(
                        silent_ms = input.last.elapsed().as_millis() as u64,
                        output_wrote_ms_ago = bt.as_deref().and_then(BtShared::since_write_ms),
                        probe_ms = asked.elapsed().as_millis() as u64,
                        answered,
                        error,
                        battery_of_10 = level,
                        charging,
                        "PlayStation pad over Bluetooth went quiet"
                    );
                }
                if !answered {
                    // SAFETY: cancel the read and wait for it to end, so
                    // nothing writes into the input buffer once we return.
                    unsafe {
                        CancelIoEx(handle, &overlapped);
                        GetOverlappedResult(handle, &overlapped, &mut got, 1);
                    }
                    break 'pad "not answering";
                }
            }
            let report = &reports.input[..got as usize];
            if bluetooth {
                let now = Instant::now();
                input.report(now, battery(kind, report, bluetooth));
                if super::super::haptics::log_enabled() {
                    input.log_window(now, bt.as_deref());
                }
                // VODKA: decide once whether this link can carry the stream.
                if let (Some(check), Some(shared)) = (link.as_mut(), bt.as_deref()) {
                    let min = min_link_rate();
                    match check.report(now, min) {
                        super::LinkVerdict::Pending => {}
                        super::LinkVerdict::Fast(rate) => {
                            link = None;
                            shared.ready.store(true, Ordering::Release);
                            tracing::info!(
                                reports_per_s = rate.round(),
                                "PlayStation pad over Bluetooth: the link is fast enough for the HD haptics stream"
                            );
                        }
                        super::LinkVerdict::Slow(rate) if super::super::haptics::bt_forced() => {
                            link = None;
                            shared.ready.store(true, Ordering::Release);
                            tracing::info!(
                                reports_per_s = rate.round(),
                                min,
                                "PlayStation pad over Bluetooth: the link looks too slow for the HD haptics stream; streaming anyway (LARP_DS_BT_HAPTICS=1)"
                            );
                        }
                        super::LinkVerdict::Slow(rate) => {
                            link = None;
                            shared.gave_up.store(true, Ordering::Release);
                            tracing::info!(
                                reports_per_s = rate.round(),
                                min,
                                "PlayStation pad over Bluetooth: the link is too slow for the HD haptics stream (its input would drop out); the pad keeps its own rumble. A faster Bluetooth adapter, or USB, plays the haptics"
                            );
                        }
                    }
                }
            }
            if wired_dualsense {
                headphones = headphones_in(kind, report, bluetooth);
            }
            // The adapter without a pad: nothing held, and no pad listed.
            let mut pulse_update: Option<Option<(u32, Instant)>> = None;
            let state = if dongle && dongle_empty(report) {
                touchpad.reset();
                pulse_update = Some(None);
                Some(None)
            } else {
                parse(kind, report, bluetooth).map(|mut state| {
                    if touchpad_mode != super::super::touchpad::TouchpadMode::Off {
                        let packets =
                            super::super::touchpad::parse_report(kind, report, bluetooth);
                        let (create_held, click_held) = raw_clicks(kind, report, bluetooth);
                        let now = Instant::now();
                        let out = touchpad.update(
                            touchpad_mode,
                            &packets,
                            click_held,
                            crate::mouselook::map_active(),
                            super::super::f10_open(),
                            now,
                        );
                        if out.click_as_menu {
                            apply_split_click(&mut state, create_held);
                        }
                        super::super::menumouse::map_touch(out.map_pan, out.map_zoom);
                        if out.clear_pulse {
                            pulse_update = Some(None);
                        }
                        if out.pulse_buttons != 0 {
                            pulse_update = Some(Some((
                                out.pulse_buttons,
                                now + super::super::touchpad::PULSE_DURATION,
                            )));
                        }
                    }
                    Some(state)
                })
            };
            if let Some(Some(pad)) = &state {
                super::note_brake_pull(pad.left_trigger);
                super::note_buttons(pad.buttons);
            }
            if let Some(state) = state
                && let Some(asked) = set(state, pulse_update)
            {
                request = asked;
            }
        };
        if sent_fused != Motors::default() {
            super::super::haptics::set_rumble(Motors::default());
        }
        // The haptics writer stops before the last reports, and before the
        // handle it writes to closes.
        let streamed = audio().is_some();
        if let Some(shared) = &bt {
            shared.stop.store(true, Ordering::Release);
        }
        if let Some(thread) = bt_thread {
            let _ = thread.join();
        }
        let last_audio = bt.as_deref().filter(|_| streamed);
        if RELEASING.load(Ordering::Acquire) {
            if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
                pad.releasing = true;
            }
            if reports.output > 0 && !wrote.is_null() {
                let mut report =
                    release_report(kind, bluetooth, reports.output, sent_lightbar.is_some());
                // Leave the pad as it was found: its jack.
                if sent_path != AudioPath::Jack {
                    with_audio_path(&mut report, kind, bluetooth, AudioPath::Jack);
                }
                if let Some(shared) = last_audio {
                    super::super::bt_haptics::for_audio_haptics(&mut report, shared.next_seq());
                }
                let _ = write(handle, wrote, &report);
            }
        }
        tracing::info!(
            why,
            pad = kind.name(),
            bluetooth,
            "PlayStation pad disconnected"
        );
        // Release adaptive triggers before closing the HID handle so resistance
        // does not stick until the pad is power-cycled (#1285).
        release_adaptive_triggers(handle, wrote, kind, bluetooth, reports.output, last_audio);
        on_pad_disconnected(id);
        // SAFETY: ours, and nothing uses them any more.
        unsafe {
            for event in [event, wrote] {
                if !event.is_null() {
                    CloseHandle(event);
                }
            }
            CloseHandle(handle);
        }
    }

    /// Writes DualSense `effect_off` (mode `0x05`) on both triggers. No-op for
    /// DualShock 4 or when output reports / write event are unavailable.
    /// `audio`: the pad's Bluetooth haptics stream, while it plays (the
    /// report then leaves the actuators to it).
    fn release_adaptive_triggers(
        handle: HANDLE,
        wrote: HANDLE,
        kind: Sony,
        bluetooth: bool,
        output_len: usize,
        audio: Option<&BtShared>,
    ) {
        if kind != Sony::DualSense || output_len == 0 || wrote.is_null() {
            return;
        }
        let off = Triggers {
            left: effect_off(),
            right: effect_off(),
        };
        let mut report = rumble_report_with_lightbar(kind, bluetooth, output_len, 0, 0, off, None);
        // VODKA: in turn with the Bluetooth writer, which may still run when
        // this is the first report of a connection.
        let went = if let Some(shared) = audio {
            let _turn = shared.turn();
            super::super::bt_haptics::for_audio_haptics(&mut report, shared.next_seq());
            let went = write(handle, wrote, &report);
            shared.wrote();
            went
        } else {
            write(handle, wrote, &report)
        };
        if !went {
            tracing::debug!(
                pad = kind.name(),
                bluetooth,
                "DualSense adaptive-trigger release report did not go out"
            );
        }
    }

    /// The pad at `path` opened for reading and writing, which pad it is and
    /// whether it is the DualShock 4 adapter; `None` when it is something
    /// else or cannot be opened.
    fn open(path: &[u16]) -> Option<(HANDLE, Reports, Sony, bool)> {
        let mut name = path.to_vec();
        name.push(0);
        // SAFETY: a terminated path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: an open device and room for its attributes.
        let ours = unsafe { HidD_GetAttributes(handle, &mut attributes) }
            .then(|| Sony::of(attributes.VendorID, attributes.ProductID))
            .flatten();
        if let Some(pad) = ours
            && let Some(reports) = Reports::for_device(handle)
        {
            let dongle = attributes.VendorID == SONY && attributes.ProductID == DONGLE;
            return Some((handle, reports, pad, dongle));
        }
        // SAFETY: just opened.
        unsafe { CloseHandle(handle) };
        None
    }

    /// The device paths of the HID devices present, without terminators
    /// (also [`super::super::generic`]'s scan).
    pub(in super::super) fn hid_paths() -> Vec<Vec<u16>> {
        let mut paths = Vec::new();
        // SAFETY: plain queries into buffers we own; the list is destroyed
        // before returning.
        unsafe {
            let mut guid = std::mem::zeroed();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(
                &guid,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if set == INVALID_HANDLE_VALUE as isize {
                return paths;
            }
            for index in 0.. {
                let mut interface = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..std::mem::zeroed()
                };
                if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut interface)
                    == 0
                {
                    break;
                }
                let mut size = 0;
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    std::ptr::null_mut(),
                    0,
                    &mut size,
                    std::ptr::null_mut(),
                );
                if size == 0 {
                    continue;
                }
                // u64s keep the detail's alignment.
                let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
                let detail = buffer
                    .as_mut_ptr()
                    .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    detail,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
                let room = (size as usize
                    - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                    / 2;
                let wide = std::slice::from_raw_parts(start, room);
                let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
                paths.push(wide[..end].to_vec());
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    /// The pads are looked for before anything reads them: the trigger
    /// effects and the speaker need them open.
    #[cfg(windows)]
    #[test]
    fn pads_are_watched_without_being_read() {
        super::watch();
        assert!(super::watching());
    }

    /// An effect the title keeps on one trigger leaves the other trigger
    /// to `SetRumble`'s level; a trigger with an effect of its own keeps it.
    #[test]
    fn an_effect_on_one_trigger_leaves_the_other_to_its_level() {
        use super::{Triggers, per_trigger};
        let mut weapon = [0u8; 11];
        weapon[..4].copy_from_slice(&[0x25, 0x44, 0x00, 0x07]);
        let mut level = [0u8; 11];
        level[0] = 0x26;
        level[9] = 40;
        let built = Triggers { left: [0; 11], right: weapon };
        let levels = Triggers { left: level, right: level };
        assert_eq!(per_trigger(built, levels), Triggers { left: level, right: weapon });
        assert_eq!(per_trigger(Triggers::default(), levels), levels, "no effect: the levels");
        assert_eq!(per_trigger(built, Triggers::default()), built, "no level: the effects");
    }

    #[test]
    fn a_playstation_pad_is_found_by_its_device_path() {
        use super::{Sony, in_path};
        let usb = r"\\?\HID#VID_054C&PID_0CE6&MI_03#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bluetooth = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#9&2b3c4d&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let edge = r"\\?\HID#VID_054C&PID_0DF2#7&aa&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4 = r"\\?\HID#VID_054C&PID_09CC#7&bb&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let xbox = r"\\?\HID#VID_045E&PID_0B13&IG_00#7&cc&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let sony_other = r"\\?\HID#VID_054C&PID_1234#7&dd&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(in_path(usb), Some(Sony::DualSense));
        assert_eq!(in_path(bluetooth), Some(Sony::DualSense));
        assert_eq!(in_path(edge), Some(Sony::DualSense));
        assert_eq!(in_path(ds4), Some(Sony::DualShock4));
        assert_eq!(in_path(xbox), None);
        assert_eq!(in_path(sony_other), None);
        // Sony headphones share the vendor id: not a pad.
        let headphones = r"\\?\hid#{0000111e-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0d58#a&2&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(in_path(headphones), None);
        assert_eq!(in_path("no ids here"), None);
    }

    use super::*;

    #[test]
    fn the_speaker_path_report_selects_the_pad_speaker_like_linux() {
        let mut r = release_report(Sony::DualSense, false, 48, false);
        let before = r.clone();
        with_audio_path(&mut r, Sony::DualSense, false, AudioPath::Speaker);
        // valid_flag0: audio control (0x80) and speaker volume (0x20), on
        // top of what the report already carried.
        assert_eq!(r[1], before[1] | 0x80 | 0x20);
        assert_eq!(r[1 + 5], 0x64, "speaker volume");
        assert_eq!(r[1 + 7], 0x30, "audio_control: output path 3");
        // valid_flag1: audio_control2, with the speaker preamp at 2.
        assert_eq!(r[2], before[2] | 0x80);
        assert_eq!(r[1 + 37], 0x02);
        // Motors and trigger effects untouched.
        assert_eq!(&r[3..5], &before[3..5]);
        assert_eq!(&r[11..33], &before[11..33]);
    }

    #[test]
    fn the_jack_path_report_puts_the_pad_back_to_its_default() {
        let mut r = release_report(Sony::DualSense, false, 48, false);
        with_audio_path(&mut r, Sony::DualSense, false, AudioPath::Speaker);
        let mut back = release_report(Sony::DualSense, false, 48, false);
        with_audio_path(&mut back, Sony::DualSense, false, AudioPath::Jack);
        assert_eq!(back[1] & 0x80, 0x80, "audio control applied");
        assert_eq!(back[1] & 0x20, 0, "speaker volume not touched");
        assert_eq!(back[1 + 7], 0, "audio_control: output path 0");
        assert_eq!(back[2] & 0x80, 0);
    }

    #[test]
    fn only_a_wired_dualsense_report_gets_an_audio_path() {
        for (pad, bluetooth, length) in [
            (Sony::DualSense, true, 547),
            (Sony::DualShock4, false, 32),
            (Sony::DualShock4, true, 547),
        ] {
            let before = release_report(pad, bluetooth, length, false);
            let mut r = before.clone();
            with_audio_path(&mut r, pad, bluetooth, AudioPath::Speaker);
            assert_eq!(r, before, "{pad:?} bluetooth={bluetooth}");
        }
        // A USB report too short to carry audio_control2 is left alone.
        let mut short = vec![0x02; 32];
        with_audio_path(&mut short, Sony::DualSense, false, AudioPath::Speaker);
        assert_eq!(short, vec![0x02; 32]);
    }

    #[test]
    fn headphones_in_the_pad_keep_its_jack() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        assert!(!headphones_in(Sony::DualSense, &usb, false));
        usb[54] = 0x01;
        assert!(headphones_in(Sony::DualSense, &usb, false));
        let mut bt = vec![0u8; 78];
        bt[0] = 0x31;
        bt[55] = 0x03;
        assert!(headphones_in(Sony::DualSense, &bt, true));
        // Not a DualSense status: never headphones.
        assert!(!headphones_in(Sony::DualShock4, &usb, false));
        assert!(!headphones_in(Sony::DualSense, &usb[..40], false));

        assert_eq!(audio_path(true, false), AudioPath::Speaker);
        assert_eq!(audio_path(true, true), AudioPath::Jack);
        assert_eq!(audio_path(false, false), AudioPath::Jack);
    }

    #[test]
    fn the_battery_is_read_where_each_link_puts_it() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[53] = 0x17; // charging, level 7
        assert_eq!(battery(Sony::DualSense, &usb, false), Some((7, 1)));
        let mut bt = vec![0u8; 78];
        bt[0] = 0x31;
        bt[54] = 0x09; // on battery, level 9
        assert_eq!(battery(Sony::DualSense, &bt, true), Some((9, 0)));
        // The wrong report for the link, another pad, or too short: unknown.
        assert_eq!(battery(Sony::DualSense, &usb, true), None);
        assert_eq!(battery(Sony::DualShock4, &usb, false), None);
        assert_eq!(battery(Sony::DualSense, &bt[..40], true), None);
    }

    #[test]
    fn a_slow_bluetooth_link_keeps_the_pad_on_its_own_rumble() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let run = |every: Duration| {
            let mut check = LinkCheck::new();
            let mut at = t0;
            loop {
                match check.report(at, LinkCheck::MIN_RATE) {
                    LinkVerdict::Pending => at += every,
                    verdict => return (verdict, at - t0),
                }
            }
        };
        // A good link: a report every 4 ms, 250 a second.
        let (verdict, took) = run(Duration::from_millis(4));
        assert!(matches!(verdict, LinkVerdict::Fast(rate) if (rate - 250.0).abs() < 1.0), "{verdict:?}");
        assert!(took >= LinkCheck::SPAN && took < LinkCheck::SPAN + Duration::from_millis(10));
        // The adapter seen on 11.12.2026: one every ~30 ms, 33 a second.
        let (verdict, _) = run(Duration::from_millis(30));
        assert!(matches!(verdict, LinkVerdict::Slow(rate) if (rate - 33.3).abs() < 1.0), "{verdict:?}");
        // Nothing is decided before the span, however fast the reports come.
        let mut check = LinkCheck::new();
        for i in 0..1000 {
            assert_eq!(check.report(t0 + Duration::from_micros(i), 100.0), LinkVerdict::Pending);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_late_bluetooth_stream_does_not_catch_up_in_a_burst() {
        use std::time::{Duration, Instant};
        let period = Duration::from_nanos(super::super::bt_haptics::PERIOD_NS);
        let t0 = Instant::now();
        // On time: the next slot follows the last one exactly.
        assert_eq!(super::host::next_slot(t0, t0, period), (t0 + period, false));
        assert_eq!(
            super::host::next_slot(t0, t0 + period / 2, period),
            (t0 + period, false)
        );
        // A write that took three periods: one period from now, not three
        // reports back to back to make up the missed slots.
        let now = t0 + period * 3;
        let (next, late) = super::host::next_slot(t0, now, period);
        assert!(late);
        assert_eq!(next, now + period);
        // Each following report then keeps a full period's distance.
        let (after, late) = super::host::next_slot(next, next, period);
        assert!(!late);
        assert_eq!(after - next, period);
    }

    #[test]
    fn automatic_input_prefers_the_remapper_in_any_slot_and_falls_back_to_hid() {
        let physical = PadState {
            buttons: A,
            ..PadState::default()
        };
        let remapped = PadState {
            buttons: Y,
            ..PadState::default()
        };
        let mut auto = super::super::AutoHid::default();
        let none = [None; super::super::PADS];
        let xinput = [None, None, Some(remapped), None];
        let mut read = |host, id| {
            let reports = auto.sample(Mode::Auto, &host, &[false; super::super::PADS], |out| {
                out.push((id, physical));
            });
            super::super::joined_input(Mode::Auto, &host, Some(reports[0].1))
        };
        assert_eq!(read(none, 1), physical);
        for _ in 0..4 {
            assert_eq!(read(xinput, 2), remapped);
        }
        assert_eq!(read(none, 2), physical);
    }

    #[test]
    fn a_surviving_hid_pad_keeps_its_slot_through_disconnect_and_reconnect() {
        let a = PadState {
            buttons: A,
            ..PadState::default()
        };
        let b = PadState {
            buttons: B,
            ..PadState::default()
        };
        let x = PadState {
            buttons: X,
            ..PadState::default()
        };
        let xinput = [None, Some(x), None, None];
        let mut assigned = [None; super::super::PADS];
        assert_eq!(
            slots(xinput, &mut assigned, || vec![(7, a), (8, b)]),
            [Some(a), Some(x), Some(b), None]
        );
        assert_eq!(
            slots(xinput, &mut assigned, || vec![(8, b)]),
            [None, Some(x), Some(b), None]
        );
        assert_eq!(
            slots(xinput, &mut assigned, || vec![(8, b), (9, a)]),
            [Some(a), Some(x), Some(b), None]
        );
    }

    #[test]
    fn the_pairing_report_holds_the_address() {
        let mut pairing = [0u8; 20];
        pairing[0] = 0x09;
        pairing[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(mac(&pairing), Some([1, 2, 3, 4, 5, 6]));
        // a pad that answered with nothing cannot be told apart
        assert_eq!(mac(&[0x09; 1]), None);
        assert_eq!(mac(&[0x09, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn a_usb_report_reads_as_a_pad() {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&[0, 255, 128, 128]); // left stick: left, down
        report[5] = 255; // L2
        report[8] = 0x20 | 2; // cross, D-pad right
        report[9] = 0x20 | 0x01; // options, L1
        let pad = parse(Sony::DualSense, &report, false).unwrap();
        assert_eq!(pad.buttons, A | RIGHT | MENU | LEFT_SHOULDER);
        assert_eq!(
            (pad.left_x, pad.left_y, pad.left_trigger),
            (-1.0, -1.0, 1.0)
        );
        assert_eq!((pad.right_x, pad.right_y), (0.0, 0.0));
    }

    #[test]
    fn bluetooth_reports_read_one_byte_further_in() {
        let mut report = [0u8; 78];
        report[0] = 0x31;
        report[2..6].copy_from_slice(&[128, 0, 255, 128]); // left up, right right
        report[7] = 255; // R2
        report[9] = 0x80 | 8; // triangle, D-pad centred
        let pad = parse(Sony::DualSense, &report, true).unwrap();
        assert_eq!(pad.buttons, Y);
        assert_eq!(
            (pad.left_y, pad.right_x, pad.right_trigger),
            (1.0, 1.0, 1.0)
        );
        // the same bytes over USB are not a pad report
        assert_eq!(parse(Sony::DualSense, &report, false), None);
    }

    #[test]
    fn the_short_bluetooth_report_reads_too() {
        let mut report = [0u8; 78];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&[128; 4]);
        report[5] = 0x40 | 4; // circle, D-pad down
        report[7] = 0x02; // touchpad click
        report[8] = 128; // L2 halfway
        let pad = parse(Sony::DualSense, &report, true).unwrap();
        assert_eq!(pad.buttons, B | DOWN | VIEW);
        assert!((pad.left_trigger - 0.5).abs() < 0.01);
    }

    #[test]
    fn a_centred_stick_reads_exactly_zero_and_the_ends_reach_one() {
        assert_eq!(stick_axis(128), 0.0);
        assert_eq!((stick_axis(0), stick_axis(255)), (-1.0, 1.0));
        assert_eq!((stick_axis(64), stick_axis(192)), (-0.5, 64.0 / 127.0));
        assert_eq!((stick_axis(127), stick_axis(129)), (-1.0 / 128.0, 1.0 / 127.0));
        // Every byte: inside the range, the exact step from the centre on
        // its side, strictly rising, and of the sign of its side.
        for v in 0..=255u8 {
            let a = stick_axis(v);
            assert!((-1.0..=1.0).contains(&a), "{v}");
            let expected = (f32::from(v) - 128.0) / if v < 128 { 128.0 } else { 127.0 };
            assert_eq!(a, expected, "{v}");
            assert_eq!(a < 0.0, v < 128, "{v}");
            assert_eq!(a > 0.0, v > 128, "{v}");
            if v < 255 {
                assert!(a < stick_axis(v + 1), "{v}");
            }
        }
    }

    #[test]
    fn every_stick_byte_reads_the_same_on_both_sticks_and_transports() {
        // Y is inverted (down on the pad is positive); X is not. Each
        // report form carries the sticks at its own offset.
        for v in 0..=255u8 {
            let a = stick_axis(v);
            let mut usb = vec![0u8; 64];
            usb[0] = 0x01;
            usb[1..5].copy_from_slice(&[v, v, v, v]);
            let mut bt_full = vec![0u8; 78];
            bt_full[0] = 0x31;
            bt_full[2..6].copy_from_slice(&[v, v, v, v]);
            let mut bt_short = vec![0u8; 10];
            bt_short[0] = 0x01;
            bt_short[1..5].copy_from_slice(&[v, v, v, v]);
            let mut ds4_bt = vec![0u8; 547];
            ds4_bt[0] = 0x11;
            ds4_bt[3..7].copy_from_slice(&[v, v, v, v]);
            let pads = [
                parse(Sony::DualSense, &usb, false),
                parse(Sony::DualSense, &bt_full, true),
                parse(Sony::DualSense, &bt_short, true),
                parse(Sony::DualShock4, &usb, false),
                parse(Sony::DualShock4, &bt_short, true),
                parse(Sony::DualShock4, &ds4_bt, true),
            ];
            for pad in pads {
                let pad = pad.unwrap();
                assert_eq!((pad.left_x, pad.right_x), (a, a), "{v}");
                assert_eq!((pad.left_y, pad.right_y), (-a, -a), "{v}");
            }
        }
        // Both sticks independently: left at rest, right at its ends.
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[1..5].copy_from_slice(&[128, 128, 0, 255]);
        let pad = parse(Sony::DualSense, &usb, false).unwrap();
        assert_eq!((pad.left_x, pad.left_y, pad.right_x, pad.right_y), (0.0, 0.0, -1.0, -1.0));
    }

    // Ported from VIscosity's hid.rs tests (commit d8db7a0), adapted to
    // this reader: sticks centre at 128 here, which reads as exactly 0.

    /// A DualSense USB report: sticks, triggers, counter, three button
    /// bytes, the rest zero.
    fn dualsense_usb(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x01;
        r[1..5].copy_from_slice(&sticks);
        r[5..7].copy_from_slice(&triggers);
        r[8..11].copy_from_slice(&buttons);
        r
    }

    fn at_rest(v: f32) -> bool {
        v == 0.0
    }

    #[test]
    fn a_dualsense_on_usb_reads_as_a_console_pad() {
        // Cross, R1, Options, D-pad down-left; left stick fully up and
        // left, right stick at rest, L2 full.
        let r = dualsense_usb([0, 0, 128, 128], [255, 0], [0x20 | 5, 0x02 | 0x20, 0]);
        let pad = parse(Sony::DualSense, &r, false).unwrap();
        assert_eq!(pad.buttons, A | RIGHT_SHOULDER | MENU | DOWN | LEFT);
        assert_eq!((pad.left_x, pad.left_y), (-1.0, 1.0));
        assert!(at_rest(pad.right_x) && at_rest(pad.right_y));
        assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
    }

    #[test]
    fn a_dualsense_on_bluetooth_reads_in_both_report_forms() {
        // The full report: the USB layout one byte later.
        let usb = dualsense_usb([255, 255, 0, 255], [0, 128], [0x80 | 8, 0x40, 0x02]);
        let mut full = vec![0x31, 0x00];
        full.extend(&usb[1..]);
        full.resize(78, 0);
        let pad = parse(Sony::DualSense, &full, true).unwrap();
        assert_eq!(pad, parse(Sony::DualSense, &usb, false).unwrap());
        assert_eq!(pad.buttons, Y | LEFT_STICK | VIEW);
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (1.0, -1.0, -1.0, -1.0)
        );
        // The short report before the full ones are asked for: buttons
        // before triggers.
        let short = [0x01, 128, 128, 128, 128, 0x10, 0x01, 0, 0, 255];
        let pad = parse(Sony::DualSense, &short, true).unwrap();
        assert_eq!(pad.buttons, X | UP | LEFT_SHOULDER);
        assert_eq!(pad.right_trigger, 1.0);
    }

    #[test]
    fn a_dualshock_4_reads_on_usb_and_bluetooth() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[1..5].copy_from_slice(&[128, 128, 255, 0]);
        usb[5] = 0x40 | 2; // circle, D-pad right
        usb[6] = 0x10 | 0x80; // share, R3
        usb[7] = 0x02; // touchpad click
        usb[8] = 0;
        usb[9] = 255;
        let pad = parse(Sony::DualShock4, &usb, false).unwrap();
        assert_eq!(pad.buttons, B | RIGHT | VIEW | RIGHT_STICK);
        assert_eq!(
            (pad.right_x, pad.right_y, pad.right_trigger),
            (1.0, 1.0, 1.0)
        );
        assert!(at_rest(pad.left_x) && at_rest(pad.left_y) && pad.left_trigger == 0.0);
        // The same 0x01 report on Bluetooth, before the full ones: the 10
        // bytes the pad sends then.
        assert_eq!(parse(Sony::DualShock4, &usb[..10], true), Some(pad));
        // The full Bluetooth report: two bytes further in.
        let mut bt = vec![0x11, 0xC0, 0x00];
        bt.extend(&usb[1..]);
        bt.resize(547, 0);
        assert_eq!(parse(Sony::DualShock4, &bt, true), Some(pad));
        // Reports that are not input state, or too short.
        assert_eq!(parse(Sony::DualShock4, &[0x05, 0, 0], false), None);
        assert_eq!(parse(Sony::DualShock4, &usb[..9], false), None);
        assert_eq!(parse(Sony::DualSense, &[], false), None);
        // A DualShock 4 report is not a DualSense's, nor the other way.
        assert_eq!(parse(Sony::DualSense, &bt, true), None);
        assert_eq!(parse(Sony::DualShock4, &[0x31; 78], true), None);
    }

    #[test]
    fn the_adapter_without_a_pad_reads_as_no_pad() {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        assert!(!dongle_empty(&report));
        report[31] = 0x04;
        assert!(dongle_empty(&report));
        // only the 64-byte USB report says so
        assert!(!dongle_empty(&report[..32]));
    }

    #[test]
    fn a_bluetooth_serial_number_holds_the_address_last_byte_first() {
        let pairing = Some([0x56, 0x34, 0x12, 0xEF, 0xCD, 0xAB]);
        assert_eq!(serial_mac("abcdef123456"), pairing);
        assert_eq!(serial_mac("AB:CD:EF:12:34:56"), pairing);
        assert_eq!(serial_mac("ab-cd-ef-12-34-56"), pairing);
        assert_eq!(serial_mac("000000000000"), None);
        assert_eq!(serial_mac("abcdef12345"), None);
        assert_eq!(serial_mac("abcdef1234567"), None);
        assert_eq!(serial_mac("Wireless Controller"), None);
        assert_eq!(serial_mac(""), None);
    }

    #[test]
    fn the_crc_is_ieee_crc_32() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn rumble_reports_put_the_motors_where_sony_reads_them() {
        // DualSense default HID fallback keeps stock v1 rumble (valid_flag0 = 0x03)
        // when non-zero motors are requested without audio haptics, while always
        // sizing USB output reports to at least 48 bytes so valid_flag2 fits.
        let r = rumble_report(
            Sony::DualSense,
            false,
            32,
            0xFF00,
            0x8000,
            Triggers::default(),
        );
        assert_eq!(r.len(), 48);
        assert_eq!(&r[..5], &[0x02, 0x03, 0x40, 0x80, 0xFF]); // 0x40: full motor power (#3116)
        assert_eq!(r[1 + 38] & 0x04, 0x00);

        // Opt-in firmware >= 2.24 v2 mode (LARP_DS_RUMBLE_V2=1) sets
        // valid_flag0 = 0x02 and valid_flag2 = 0x04 (COMPATIBLE_VIBRATION2).
        let r_v2 = rumble_report_with_options(
            Sony::DualSense,
            false,
            48,
            0xFF00,
            0x8000,
            Triggers::default(),
            DualSenseOutput {
                rumble_v2: true,
                ..Default::default()
            },
        );
        assert_eq!(&r_v2[..5], &[0x02, 0x02, 0x40, 0x80, 0xFF]);
        assert_eq!(r_v2[1 + 38] & 0x04, 0x04);

        let r = rumble_report(Sony::DualShock4, false, 32, 0x1000, 0x2000, Triggers::default());
        assert_eq!(r.len(), 32);
        assert_eq!(&r[..6], &[0x05, 0x01, 0x00, 0x00, 0x20, 0x10]);
        // Over Bluetooth the CRC ends the 78-byte report however long the
        // write is.
        for pad in [Sony::DualSense, Sony::DualShock4] {
            for length in [78, 547] {
                let r = rumble_report(pad, true, length, 0xFFFF, 0, Triggers::default());
                assert_eq!(r.len(), length);
                let crc = crc32(&[&[0xA2], &r[..74]]);
                assert_eq!(&r[74..78], &crc.to_le_bytes());
                assert!(r[78..].iter().all(|&b| b == 0));
            }
        }
        let r = rumble_report(Sony::DualSense, true, 547, 0xFFFF, 0, Triggers::default());
        assert_eq!(&r[..7], &[0x31, 0x00, 0x10, 0x03, 0x40, 0x00, 0xFF]);
        assert_eq!(r[3 + 38] & 0x04, 0x00);
        let r = rumble_report(Sony::DualShock4, true, 547, 0xFFFF, 0, Triggers::default());
        assert_eq!(&r[..8], &[0x11, 0xC0, 0x00, 0x01, 0x00, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn dualsense_reports_set_full_motor_power() {
        let usb = rumble_report(Sony::DualSense, false, 48, 0, 0, Triggers::default());
        assert_eq!(usb[2] & 0x40, 0x40);
        assert_eq!(usb[37], 0);
        let bt = rumble_report(Sony::DualSense, true, 78, 0, 0, Triggers::default());
        assert_eq!(bt[4] & 0x40, 0x40);
        assert_eq!(bt[39], 0);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());
        // DualShock 4 reports carry no such field.
        let ds4 = rumble_report(Sony::DualShock4, false, 32, 0, 0, Triggers::default());
        assert!(ds4.iter().skip(1).all(|&b| b == 0 || b == 0x01));
    }

    #[test]
    fn dualsense_reports_carry_trigger_effects() {
        let triggers = Triggers {
            right: [0x06, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            left: [0x03, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
        };
        // With zero rumble, valid_flag0 keeps bits 0/1 cleared so USB audio haptics
        // are never silenced while updating adaptive triggers.
        let r = rumble_report(Sony::DualSense, false, 48, 0, 0, triggers);
        assert_eq!(r[1], 0x04 | 0x08);
        assert_eq!(r[1 + 38] & 0x04, 0);
        assert_eq!(&r[11..22], &triggers.right);
        assert_eq!(&r[22..33], &triggers.left);

        // Bluetooth moves the shared part three bytes in, so the effects do
        // too.
        let r = rumble_report(Sony::DualSense, true, 547, 0, 0, triggers);
        assert_eq!(r[3], 0x04 | 0x08);
        assert_eq!(r[3 + 38] & 0x04, 0);
        assert_eq!(&r[13..24], &triggers.right);
        assert_eq!(&r[24..35], &triggers.left);

        // The DualShock 4 has no adaptive triggers; only the motors.
        let r = rumble_report(Sony::DualShock4, false, 32, 0, 0, triggers);
        assert_eq!(r[1], 0x01);
        assert!(r[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn audio_haptics_mode_keeps_hid_rumble_flags_clear_while_preserving_triggers_and_lightbar() {
        let triggers = Triggers {
            right: [0x21, 0xFF, 0x03, 0, 0, 0, 0, 0, 0, 0, 0],
            left: [0u8; 11],
        };
        // Even with non-zero motor speeds passed in, audio_haptics_active keeps
        // HID rumble flags (valid_flag0 0x01/0x02 and valid_flag2 0x04) cleared
        // so DualSense USB ch 3-4 stay unmuted, while delivering triggers and
        // lightbar and leaving power_save_control (valid_flag1 0x02) untouched.
        let r = rumble_report_with_options(
            Sony::DualSense,
            false,
            48,
            0xFFFF,
            0xFFFF,
            triggers,
            DualSenseOutput {
                lightbar: Some([0x10, 0x20, 0x30]),
                audio_haptics_active: true,
                rumble_v2: true,
            },
        );
        assert_eq!(r[0], 0x02);
        assert_eq!(r[1], 0x04); // right trigger only — no 0x01 or 0x02
        assert_eq!(r[2], 0x04 | 0x40); // lightbar and full motor power (#3116) — no power_save_control bit
        assert_eq!((r[3], r[4]), (0, 0)); // motors zeroed
        assert_eq!(r[1 + 38], 0x02); // lightbar setup only — no 0x04 vibration v2
        assert_eq!(&r[11..22], &triggers.right);
        assert_eq!(&r[45..48], &[0x10, 0x20, 0x30]);
    }

    /// VODKA stack (#1909 + #3351): while a Bluetooth pad's 0x32 stream owns
    /// the actuators, its 0x31 reports are built as `audio_haptics_active`,
    /// so `LARP_DS_RUMBLE_V2`'s valid_flag2 bit (which `for_audio_haptics`
    /// does not clear) stays off too.
    #[test]
    fn a_bluetooth_report_beside_the_0x32_stream_carries_no_rumble_v2_bit() {
        let mut r = rumble_report_with_options(
            Sony::DualSense,
            true,
            547,
            0xFFFF,
            0x8000,
            Triggers::default(),
            DualSenseOutput {
                audio_haptics_active: true,
                rumble_v2: true,
                ..Default::default()
            },
        );
        super::super::bt_haptics::for_audio_haptics(&mut r, 5);
        assert_eq!(r[0], 0x31);
        assert_eq!(r[1], 5 << 4, "the stream's sequence");
        assert_eq!(r[3] & 0x03, 0, "no rumble emulation");
        assert_eq!(r[3 + 38] & 0x04, 0, "no COMPATIBLE_VIBRATION2");
        assert_eq!((r[5], r[6]), (0, 0), "motors still");
        let crc = crc32(&[&[0xA2], &r[..74]]);
        assert_eq!(&r[74..78], &crc.to_le_bytes());
    }

    #[test]
    fn trigger_levels_use_the_vibration_form_and_release_cleanly() {
        let eff = vibration(1.0);
        assert_eq!(eff[0], 0x26);
        assert_eq!(&eff[1..3], &[0xFF, 0x03]);
        assert_eq!(&eff[3..7], &[0xFF, 0xFF, 0xFF, 0x3F]);
        assert_eq!(eff[9], 80);
        assert_eq!(vibration(0.0), [0u8; 11]);

        let active = Triggers {
            left: eff,
            right: [0u8; 11],
        };
        let released = resolve_trigger_transition(active, Triggers::default());
        assert_eq!(released.left, effect_off());
        assert_eq!(released.right, [0u8; 11]);
    }

    #[test]
    fn title_presets_encode_multi_position_and_lightbar() {
        let pistol = title_presets::resistance([1, 1, 1, 1, 1, 1, 1, 1, 2, 1]);
        assert_eq!(pistol[0], 0x21);
        assert_eq!(&pistol[1..3], &[0xFF, 0x03]);
        // Zone 8 has strength 2 (encoded 1), others have strength 1 (encoded 0).
        let packed = u32::from_le_bytes(pistol[3..7].try_into().unwrap());
        assert_eq!((packed >> (3 * 8)) & 0x7, 1);
        assert_eq!((packed >> (3 * 7)) & 0x7, 0);

        let brake = title_presets::resistance(title_presets::VEH_BRAKE_HEAVY);
        assert_eq!(brake[0], 0x21);
        // Zones 0..=2 disabled (0), zones 3..=9 enabled -> 0b11_1111_1000 = 0x03F8.
        assert_eq!(&brake[1..3], &[0xF8, 0x03]);

        let usb = rumble_report_with_lightbar(
            Sony::DualSense,
            false,
            48,
            0,
            0,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_MAGENTA),
        );
        assert_eq!(usb[2] & 0x04, 0x04);
        assert_eq!(&usb[45..48], &[0xF3, 0x30, 0xD9]);

        let bt = rumble_report_with_lightbar(
            Sony::DualSense,
            true,
            547,
            0,
            0,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_RED),
        );
        assert_eq!(bt[4] & 0x04, 0x04);
        assert_eq!(&bt[47..50], &[0xFF, 0x00, 0x00]);
    }

    #[test]
    fn dualshock4_lightbar_report_sets_rgb_over_usb_and_bluetooth_and_resets_on_exit() {
        // USB report 0x05: flags at [1] (0x01 rumble | 0x02 LED = 0x03), RGB at [6..9].
        let usb = rumble_report_with_lightbar(
            Sony::DualShock4,
            false,
            32,
            0x8000,
            0x4000,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_MAGENTA),
        );
        assert_eq!(usb[0], 0x05);
        assert_eq!(usb[1], 0x03);
        assert_eq!((usb[4], usb[5]), (0x40, 0x80));
        assert_eq!(&usb[6..9], &title_presets::LIGHTBAR_MAGENTA);

        // Bluetooth report 0x11: flags at [3] (0x03), RGB at [8..11], valid CRC-32 at [74..78].
        let bt = rumble_report_with_lightbar(
            Sony::DualShock4,
            true,
            547,
            0x2000,
            0x1000,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_RED),
        );
        assert_eq!(bt[0], 0x11);
        assert_eq!(bt[1], 0xC0);
        assert_eq!(bt[3], 0x03);
        assert_eq!((bt[6], bt[7]), (0x10, 0x20));
        assert_eq!(&bt[8..11], &title_presets::LIGHTBAR_RED);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());

        // Exit release with reset_lightbar = true restores default PlayStation blue.
        let reset_usb = release_report(Sony::DualShock4, false, 32, true);
        assert_eq!(reset_usb[1], 0x03);
        assert_eq!((reset_usb[4], reset_usb[5]), (0, 0));
        assert_eq!(&reset_usb[6..9], &LIGHTBAR_DEFAULT);

        // Without a lightbar colour, LED flag stays clear (0x01).
        let no_led = rumble_report(Sony::DualShock4, false, 32, 0x8000, 0, Triggers::default());
        assert_eq!(no_led[1], 0x01);
        assert_eq!(&no_led[6..9], &[0, 0, 0]);
    }

    #[test]
    fn sony_pads_are_known_by_vendor_and_product() {
        assert_eq!(Sony::of(0x054C, 0x0CE6), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x0DF2), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x05C4), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x09CC), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0BA0), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0268), None); // DualShock 3
        assert_eq!(Sony::of(0x045E, 0x0B12), None);
    }

    #[test]
    fn env_parsers_trim_cmd_trailing_spaces() {
        // Windows cmd `set VAR=0 && ...` leaves a trailing space on the value.
        assert_eq!(parse_trigger_setting(None), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("   ")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("0")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("0 ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some(" off ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("FALSE")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("1 ")), TriggerSetting::ForceOn);
        assert_eq!(parse_trigger_setting(Some(" true ")), TriggerSetting::ForceOn);
        assert_eq!(parse_trigger_setting(Some("2 ")), TriggerSetting::Test);
        assert_eq!(parse_trigger_setting(Some(" 3 ")), TriggerSetting::Demo);

        assert_eq!(parse_dualsense_mode(None), Mode::Auto);
        assert_eq!(parse_dualsense_mode(Some("0 ")), Mode::Off);
        assert_eq!(parse_dualsense_mode(Some(" off ")), Mode::Off);
        assert_eq!(parse_dualsense_mode(Some("1 ")), Mode::Both);
        assert_eq!(parse_dualsense_mode(Some(" Native ")), Mode::Native);
        assert_eq!(parse_dualsense_mode(Some("oops")), Mode::Auto);

        assert!(parse_flag(Some("1")));
        assert!(parse_flag(Some("1 ")));
        assert!(parse_flag(Some(" true ")));
        assert!(!parse_flag(Some("0 ")));
        assert!(!parse_flag(None));

        assert!(parse_wall_mode(Some("wall")));
        assert!(parse_wall_mode(Some("wall ")));
        assert!(parse_wall_mode(Some(" WALL ")));
        assert!(!parse_wall_mode(Some("0 ")));
        assert!(!parse_wall_mode(None));

        let wall = vibration_for_mode(1.0, true);
        assert_eq!(wall[0], 0x21);
        assert_eq!(wall[9], 0);
        let vib = vibration_for_mode(1.0, false);
        assert_eq!(vib[0], 0x26);
        assert_eq!(vib[9], 80);
    }

    #[test]
    fn exit_release_report_releases_both_triggers_and_stops_motors() {
        let usb = release_report(Sony::DualSense, false, 48, false);
        assert_eq!(usb[0], 0x02);
        // Rumble bits (0x01/0x02) cleared to stop motors and keep USB audio haptics enabled.
        assert_eq!(usb[1], 0x04 | 0x08);
        assert_eq!(usb[1 + 38] & 0x04, 0);
        assert_eq!(usb[2] & 0x04, 0); // lightbar untouched
        assert_eq!((usb[3], usb[4]), (0, 0)); // motors off
        assert_eq!(&usb[11..22], &effect_off()); // R2 off (0x05)
        assert_eq!(&usb[22..33], &effect_off()); // L2 off (0x05)

        let bt = release_report(Sony::DualSense, true, 547, true);
        assert_eq!(bt[0], 0x31);
        assert_eq!(bt[3], 0x04 | 0x08);
        assert_eq!(bt[3 + 38] & 0x04, 0);
        assert_eq!(bt[4] & 0x04, 0x04); // lightbar reset requested
        assert_eq!((bt[5], bt[6]), (0, 0));
        assert_eq!(&bt[13..24], &effect_off());
        assert_eq!(&bt[24..35], &effect_off());
        assert_eq!(&bt[47..50], &LIGHTBAR_DEFAULT);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());

        let ds4 = release_report(Sony::DualShock4, false, 32, false);
        assert_eq!(&ds4[..6], &[0x05, 0x01, 0x00, 0x00, 0x00, 0x00]);
    }

    #[cfg(windows)]
    fn pads() -> Vec<(u64, PadState)> {
        let mut out = Vec::new();
        pads_into(&mut out);
        out
    }

    /// With a pad connected: sends the fixed test effect (feedback on the
    /// right trigger, a weapon stop on the left) for a few seconds. A pad that
    /// takes it is easy to tell from one that does not.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a pad: cargo test -p larp-hle connected_playstation_triggers -- --ignored --nocapture"]
    fn connected_playstation_triggers() {
        use std::time::{Duration, Instant};
        // `test_mode` is read once, and nothing else has asked yet.
        // SAFETY: this test runs by itself; no other thread reads the environment.
        unsafe { std::env::set_var("LARP_DS_TRIGGERS", "2") };
        let found = Instant::now();
        while pads().is_empty() && found.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("sending the fixed trigger effect for 8 seconds");
        std::thread::sleep(Duration::from_secs(8));
    }

    #[test]
    fn zero_strength_vibration_releases_trigger_off() {
        // #875: mode 0x26 with strength 0 must emit effect_off (0x05), not an
        // all-zones-enabled payload with force=0 (which DualSense latches stiff).
        let zero_vib = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Vibration {
            position: 0,
            amplitude: 0,
            frequency: 40,
        });
        assert_eq!(zero_vib, effect_off());
        // Sub-threshold scalar rumble rounding to force=0 must not emit mode 0x26/0x21.
        assert_eq!(vibration_for_mode(0.05, false), [0u8; 11]);
        assert_eq!(vibration_for_mode(0.05, true), [0u8; 11]);
        let active = Triggers {
            left: [0; 11],
            right: vibration(0.5),
        };
        let released = resolve_trigger_transition(active, Triggers::default());
        assert_eq!(released.right, effect_off());
    }

    #[test]
    fn lightbar_color_parser_supports_off_and_named_presets() {
        assert_eq!(parse_lightbar_color("off"), Some([0, 0, 0]));
        assert_eq!(parse_lightbar_color(" OFF "), Some([0, 0, 0]));
        assert_eq!(parse_lightbar_color("blue"), Some(LIGHTBAR_DEFAULT));
        assert_eq!(parse_lightbar_color("#FF0080"), Some([0xFF, 0x00, 0x80]));
        assert_eq!(parse_lightbar_color("red "), Some(title_presets::LIGHTBAR_RED));
        assert_eq!(parse_lightbar_color("invalid"), None);
    }

    static STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn live_lightbar_override_updates_and_returns_to_dynamic() {
        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *LIVE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *TITLE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        let _reset = Reset;

        set_live_lightbar(Some("off"));
        assert_eq!(lightbar(), Some([0, 0, 0]));
        set_live_lightbar(Some("magenta"));
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_MAGENTA));
        set_live_lightbar(Some("blue"));
        assert_eq!(lightbar(), Some(LIGHTBAR_DEFAULT));
        set_live_lightbar(Some("dynamic"));
        assert_eq!(lightbar(), Some(LIGHTBAR_DEFAULT));
        *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(title_presets::LIGHTBAR_RED);
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_RED));
    }

    /// A DualSense plugged in after start turns the effects on, and pulling
    /// the last one out turns them off again, with no restart (`auto`).
    #[cfg(windows)]
    #[test]
    fn the_effects_follow_a_pad_plugged_in_and_pulled_out() {
        use std::sync::atomic::Ordering;

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CONNECTED_NOW.store(false, Ordering::Release);
                host::on_pad_disconnected(42);
                sync_active_hooks();
                clear_effects();
                super::super::haptics::reset_for_test();
            }
        }
        let _reset = Reset;
        if trigger_setting() != TriggerSetting::Auto || mode() == Mode::Off {
            return; // the environment asked for a fixed setting
        }
        CONNECTED_NOW.store(false, Ordering::Release);
        assert!(!enabled(), "no pad: standby");

        host::insert_test_pad(41, false);
        host::on_pad_connected();
        assert!(super::connected_now());
        assert!(enabled(), "plugged in: the effects go to the pad");

        host::on_pad_disconnected(41);
        assert!(!super::connected_now());
        assert!(!enabled(), "pulled out: standby again");
        assert_eq!(triggers(), Triggers::default(), "nothing kept for the next pad");

        host::insert_test_pad(42, false);
        host::on_pad_connected();
        assert!(enabled(), "plugged in again");
    }

    #[cfg(windows)]
    #[test]
    fn live_trigger_intensity_scales_and_releases_active_effects() {
        use std::sync::atomic::Ordering;

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                LIVE_TRIGGER_INTENSITY.store(0xFF, Ordering::Release);
                RELEASING.store(false, Ordering::Release);
                CONNECTED_NOW.store(false, Ordering::Release);
                sync_active_hooks();
                clear_effects();
            }
        }
        let _reset = Reset;

        CONNECTED_NOW.store(true, Ordering::Release);
        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers {
            left: [0; 11],
            right: weapon,
        };

        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right[3], 7);
        set_live_trigger_intensity("medium");
        assert_eq!(triggers().right[3], 4);
        set_live_trigger_intensity("weak");
        assert_eq!(triggers().right[3], 2);
        set_live_trigger_intensity("off");
        assert_eq!(triggers(), Triggers::default());
        assert_eq!(
            resolve_trigger_transition(Triggers { left: [0; 11], right: weapon }, triggers()).right,
            effect_off()
        );
        // Switching back to strong restores the original full-strength effect immediately.
        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right, weapon);
    }

    /// Effects as the title hands them to [`capture`], through the mute.
    #[cfg(windows)]
    #[test]
    fn zero_strength_keeps_resistance_and_mutes_trigger_vibration() {
        use super::super::{Feedback, set_feedback_strength};
        use std::ffi::c_void;

        // The strength is global: other tests must not see it at zero.
        const CHILD: &str = "LARP_TEST_TRIGGERS_AT_ZERO_STRENGTH";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("LARP_DS_TRIGGERS", "1")
                .env_remove("LARP_DS_TRIGGER_STRENGTH")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // The title's effect object. Its padding holds the kind for `kind`.
        #[repr(C)]
        struct Effect {
            vtable: *const Getter,
            target: u32,
            kind: i32,
            values: [u8; 16],
        }
        type Getter = unsafe extern "system" fn(*const c_void) -> i32;
        unsafe extern "system" fn kind(object: *const c_void) -> i32 {
            // SAFETY: only called on an `Effect` below.
            unsafe { (*object.cast::<Effect>()).kind }
        }
        static VTABLE: [Getter; 2] = [kind, kind];
        const L2: u32 = 2;
        const R2: u32 = 3;
        const RELEASE: i32 = 2;
        const RESISTANCE: i32 = 3;
        const WEAPON: i32 = 4;
        const VIBRATION: i32 = 5;
        let send = |target, kind_of: i32, v: [u8; 3]| {
            let mut values = [0; 16];
            values[..3].copy_from_slice(&v);
            let effect = Effect {
                vtable: VTABLE.as_ptr(),
                target,
                kind: kind_of,
                values,
            };
            let objects = [(&raw const effect).cast::<c_void>()];
            // A pointer to the objects, then how many.
            let list = [objects.as_ptr() as usize, 1];
            // `capture` wants the vtable and the getter inside the image.
            let base = (VTABLE.as_ptr() as usize).min(kind as *const () as usize);
            // SAFETY: the layout `capture` reads, alive for the call.
            unsafe { capture(base, list.as_ptr().cast()) };
        };
        let modes = || (triggers().left[0], triggers().right[0]);

        set_feedback_strength(10);
        send(L2, RESISTANCE, [0, 4, 0]);
        send(R2, VIBRATION, [0, 8, 30]);
        assert_eq!(modes(), (0x21, 0x26));
        let held = triggers().left;

        // A held resistance stays, a held vibration stops.
        set_feedback_strength(0);
        assert_eq!(triggers().left, held);
        assert_eq!(modes(), (0x21, 0));
        // Still held when turned up: it goes on, as the title does not send
        // it again.
        set_feedback_strength(10);
        assert_eq!(modes(), (0x21, 0x26));
        set_feedback_strength(0);
        assert_eq!(modes(), (0x21, 0));
        // Nor does the vibration `SetRumble` asks for start.
        set_levels(Feedback::current(), 1.0, 1.0);
        assert_eq!(modes(), (0x21, 0));

        // New effects at zero: the title sends each only once.
        send(L2, RESISTANCE, [0, 8, 0]);
        assert_ne!(triggers().left, held);
        let changed = triggers().left;
        send(R2, WEAPON, [2, 6, 8]);
        assert_eq!(modes(), (0x21, 0x25));
        // A release at zero is a release.
        send(R2, RELEASE, [0; 3]);
        assert_eq!(modes(), (0x21, 0));

        // Turned up again: nothing sent meanwhile was lost.
        set_feedback_strength(5);
        assert_eq!(triggers().left, changed);
        assert_eq!(modes(), (0x21, 0));
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_is_idempotent_uninitialized_and_through_disconnect_with_active_trigger() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                RELEASING.store(false, Ordering::Release);
                CONNECTED_NOW.store(false, Ordering::Release);
                sync_active_hooks();
                clear_effects();
                super::super::haptics::reset_for_test();
            }
        }
        let _reset = Reset;

        // 1. Repeated shutdown when the PS5 backend was never initialized:
        //    idempotent, returns false, and never spawns the haptics thread.
        super::super::shutdown();
        super::super::shutdown();
        assert!(!super::super::stop_playstation_rumble());
        assert!(!super::super::haptics::player_started_for_test());
        assert_eq!(triggers(), Triggers::default());

        // Reset releasing flag for the active-trigger disconnect & shutdown scenarios.
        RELEASING.store(false, Ordering::Release);
        super::super::haptics::reset_for_test();

        // 2. Pad connects (partial init: state = None) while an adaptive trigger
        //    and dynamic lightbar are active, then disconnects mid-effect.
        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        let active = Triggers {
            left: [0; 11],
            right: weapon,
        };
        host::insert_test_pad(9001, true);
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(title_presets::LIGHTBAR_RED);
        assert_eq!(triggers(), active);
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_RED));

        host::on_pad_disconnected(9001);
        assert!(!CONNECTED_NOW.load(Ordering::Acquire));
        assert_eq!(triggers(), Triggers::default());
        assert_eq!(lightbar(), None);
        // Any active trigger transitions cleanly to DualSense mode 0x05 (off).
        let transition = resolve_trigger_transition(active, triggers());
        assert_eq!(transition.right, effect_off());

        // Repeated shutdown after disconnect must remain a fast no-op.
        super::super::shutdown();
        super::super::shutdown();
        assert!(!super::super::stop_playstation_rumble());

        // 3. Concurrent disconnect during shutdown while a trigger is active
        //    (e.g. host_gpu_failed + PadReleaseGuard unwinding simultaneously):
        //    first shutdown wakes promptly on disconnect, second is a no-op.
        RELEASING.store(false, Ordering::Release);
        super::super::haptics::reset_for_test();
        host::insert_test_pad(9002, true);
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        let disconnector = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(15));
            let rel = release_report(Sony::DualSense, false, 48, true);
            assert_eq!(&rel[11..22], &effect_off());
            assert_eq!(&rel[22..33], &effect_off());
            host::on_pad_disconnected(9002);
        });
        let started = Instant::now();
        assert!(stop_rumble());
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "shutdown should wake promptly when the pad finishes releasing"
        );
        disconnector.join().unwrap();
        // Second and third shutdown calls (e.g. PadReleaseGuard drop) are idempotent.
        super::super::shutdown();
        assert!(!stop_rumble());
        // Late `set_levels` during shutdown must not repopulate trigger state.
        set_levels(super::super::Feedback::current(), 1.0, 1.0);
        assert_eq!(triggers(), Triggers::default());
    }

    /// With a pad connected: rumbles each PlayStation pad for a second, then
    /// prints every change of state for `LARP_PAD_SECONDS` (default 20).
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a pad: cargo test -p larp-hle connected_playstation_pads -- --ignored --nocapture"]
    fn connected_playstation_pads() {
        use std::time::{Duration, Instant};
        let found = Instant::now();
        while pads().is_empty() && found.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let ids: Vec<u64> = pads().iter().map(|&(id, _)| id).collect();
        eprintln!("PlayStation pads: {ids:?}");
        for &id in &ids {
            rumble(id, super::super::Feedback::current().motors(0xFFFF, 0x8000));
        }
        std::thread::sleep(Duration::from_secs(1));
        for &id in &ids {
            rumble(id, super::super::Motors::default());
        }
        let seconds = std::env::var("LARP_PAD_SECONDS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(20);
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut last = Vec::new();
        while Instant::now() < end {
            let now = pads();
            if now != last {
                for (id, pad) in &now {
                    eprintln!(
                        "pad {id}: buttons {:#06x} lt {:.2} rt {:.2} left ({:.2}, {:.2}) right ({:.2}, {:.2})",
                        pad.buttons,
                        pad.left_trigger,
                        pad.right_trigger,
                        pad.left_x,
                        pad.left_y,
                        pad.right_x,
                        pad.right_y
                    );
                }
                last = now;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}
