//! DualSense haptics (`LARP_DS_HAPTICS`, default on when a PlayStation
//! controller is detected; `0` disables): the PS5 build's haptic sounds,
//! played on the controller's actuators. Ported from lobomfz/VIctory-xmem#273
//! (`crates/victory-loader/src/haptics.rs`, f9b5585), Windows only.
//!
//! Sounds meant for the pad's actuators carry effect route 7, which both
//! builds' mixers send to the `PadHaptics` mix group. A mix group is one of
//! the title's software submixes: per channel, a buffer of 256 floats each
//! mixer frame (pointers at group+0x670, channel count at group+0x7d0). The
//! PS5 build hands that stereo submix to its pad's haptics port; the Xbox
//! build makes the same group but gives it no output (no sends, nothing at
//! group+0x7b0), so it reaches no speaker.
//!
//! A hook in front of the mixer's per-group output step (`0x144e59960`, run
//! on the title's mixer thread once per frame for each live group) copies
//! that group's two channels into a ring; a thread of ours plays the ring on
//! channels 3 and 4 (the actuators) of the controller's 4-channel USB audio
//! endpoint, "Speakers (DualSense Wireless Controller)", through WASAPI in
//! shared mode. When the group has nothing to play the title skips it, and
//! the endpoint plays silence. While USB audio haptics is streaming,
//! `playstation.rs` keeps HID rumble emulation bits cleared (otherwise
//! DualSense hardware mutes USB channels 3–4), and `SetRumbleState(low,
//! high)` is fused directly into the 48 kHz stereo actuator stream via
//! [`RumbleSynth`] with sidechain ducking and a smooth soft-knee limiter
//! (`LARP_HAPTICS_RUMBLE_MIX`, default `0.65`; `0` for `PadHaptics` only).
//!
//! The pad's speaker is a different route. The PS5 build makes a second,
//! mono group named `Pad` right after `PadHaptics` and sends effect route 6
//! to it (its route switch: 6 -> `Pad`, 7 -> `PadHaptics`); that group is
//! what its pad speaker plays: the phone's ring and dial tones and the like.
//! The Xbox build makes no `Pad` group, and its route switch
//! (`0x144de7250`) returns group 0, the main mix, for route 6; before it
//! is even asked, the voice path (`0x144de6730`) rewrites route 6 to 2
//! because the manager says it has no pad speaker. So those sounds play on
//! the TV. To get the PS5's behaviour we make that group
//! (by the title's own group constructor, right after `PadHaptics`,
//! as the PS5 build does), keep route 6 in the voice path instead of the
//! rewrite to 2, let route 6 take the voice path's ordinary send (its own
//! branch there makes none), point route 6 of the switch's jump table at it,
//! and play its frames on channels 1 and 2. Route 6 goes to `Pad` only while
//! the controller's endpoint is playing; otherwise (no USB pad, haptics off,
//! `LARP_DS_SPEAKER=0`) it returns 0 as the Xbox build does, and those sounds
//! stay on the TV. `LARP_DS_SPEAKER_GAIN_DB` sets the speaker's gain (default
//! 0 dB).
//!
//! The title plays every route 6 sound on the front centre alone (it sets
//! the voice's speaker mask to 0x10 at `0x141481846`). With stereo output
//! its panner folds the centre into left and right; with 5.1 and 7.1 it
//! leaves it on channel 5 (index 4), and the mixer drops the channels a
//! group does not have. So our group has six channels and [`take`] does the
//! fold: with two, those sounds were silent whenever the title chose a
//! surround layout for Windows' default output.
//!
//! Gain: the title's audio settings give haptics +14 dB on PC with a PS5
//! controller (`Haptics_PC_With_PS5_Controller_Gain`, our case: Windows
//! audio to the controller) and +20 dB on the PS5 (`Haptics_PS5_Gain`); the
//! Xbox build applies neither. The default is +20 dB: captures of the same
//! menu moves on both consoles give the PS5's haptics port exactly the Xbox
//! group x 10 (+20.0 dB), clamped to full scale; gun shots match at +20 dB
//! too. `LARP_HAPTICS_GAIN_DB` overrides it. While fused rumble plays, the
//! soft-knee limiter ([`soft_limit`]) keeps the sum clean; otherwise the
//! haptics are clamped to full scale. `LARP_HAPTICS_LOG=1`
//! logs the groups' state once, the levels and frame counts every few
//! seconds, and the start, level and end of each sound on the pad speaker:
//! 500-ms windows whose peak is at or above `LARP_HAPTICS_LEVEL_DB`
//! (default -60 dBFS) are one event; two quiet windows end it.
//!
//! Over Bluetooth Windows makes no audio endpoint for the pad: there the
//! pad's reader takes the ring instead ([`bt_take`]) and sends it as HID
//! reports (`super::bt_haptics`), unless a pad on USB is playing it.
//! VODKA: `LARP_DS_BT_HAPTICS=0` turns that Bluetooth stream off alone.

use std::f32::consts::TAU;
#[cfg(windows)]
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

#[cfg(all(windows, feature = "diagnostics"))]
mod cadence;

/// The mixer's per-group output step (title offset) and its first 17 bytes
/// (`push rsi; push rdi; push rbx; sub rsp, 0xa0; mov rsi, [rcx+0x7b0]`, all
/// position independent).
const OUTPUT_STEP: usize = 0x4e5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x48, 0x8b, 0xb1, 0xb0, 0x07, 0x00,
    0x00,
];
/// The mix group manager (a pointer, title offset) and the `PadHaptics`
/// group's index (u16, a field of the audio engine object at 0x14aa31d00).
const MANAGER: usize = 0xa92_4088;
const PAD_HAPTICS_ID: usize = 0xaa3_6944;
/// In the manager: group count (u32) and the groups (pointer).
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
/// In a group: channel buffer pointers, channel count, output object,
/// output (send) count.
const GROUP_BUFFERS: usize = 0x670;
/// The pointers it has room for.
const BUFFERS_MAX: usize = 36;
const GROUP_CHANNELS: usize = 0x7d0;
const GROUP_OUTPUT: usize = 0x7b0;
const GROUP_SENDS: usize = 0x7cc;
/// In the manager: how many groups its array has room for (u32, 132).
const GROUP_CAPACITY: usize = 0x10;
/// In the manager: the groups the mixer runs without an output (pointers)
/// and their count (i32), which `register_group` appends to.
const REGISTERED: usize = 0x1240;
const REGISTERED_COUNT: usize = 0x12d0;
const REGISTERED_MAX: i32 = ((REGISTERED_COUNT - REGISTERED) / 8) as i32;

/// The pad speaker's group (see the module header).
///
/// `PadHaptics`'s maker ends in a tail call to `register_group(manager,
/// group)`: `jmp 0x1458fbaa0` at this offset, which we point at our own
/// maker of the `Pad` group.
const PAD_HAPTICS_TAIL: usize = 0x5cb_302b;
const PAD_HAPTICS_TAIL_BYTES: [u8; 5] = [0xe9, 0x70, 0x8a, 0xc4, 0xff];
/// `register_group(manager, group)` and its first instructions.
const REGISTER_GROUP: usize = 0x58f_baa0;
const REGISTER_GROUP_PROLOGUE: [u8; 7] = [0x48, 0x63, 0x81, 0xd0, 0x12, 0x00, 0x00];
/// `create_group(manager, name, channels, u8 1, u8 0, i32 -1) -> group` and
/// its first instructions; `PadHaptics` is made with 2 channels, the PS5's
/// `Pad` with 1.
const CREATE_GROUP: usize = 0x180_e380;
const CREATE_GROUP_PROLOGUE: [u8; 12] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x38,
];
/// The route switch's jump table (i32 offsets from the table, for routes 2
/// to 14) and the two entries we check: route 6's, the switch's `ret` with
/// group 0, and route 7's, `PadHaptics`.
const ROUTE_TABLE: usize = 0x674_f470;
const ROUTE_FIRST: usize = 2;
const ROUTE_SPEAKER: usize = 6;
const ROUTE_HAPTICS: usize = 7;
const ROUTE_NONE_TARGET: usize = 0x4de_7317;
const ROUTE_HAPTICS_TARGET: usize = 0x4de_7344;
/// Before the lookup, the voice path (`0x144de6730`) rewrites route 6 to 2
/// unless the manager's `has pad speaker` (vtable +0x30) says yes, which on
/// the Xbox build it never does: `mov edi, 2` at this offset, then a jump
/// back to the lookup. We point it at a stub that loads the route from
/// [`route_six_slot`]: 6 while the pad speaker plays, else 2 as before.
const ROUTE_REWRITE: usize = 0x4de_69cf;
const ROUTE_REWRITE_BYTES: [u8; 10] = [0xbf, 0x02, 0x00, 0x00, 0x00, 0xe9, 0xdf, 0xfd, 0xff, 0xff];
/// Where the rewrite's jump goes on.
const ROUTE_REWRITE_NEXT: usize = 0x4de_67b8;
/// After the lookup, the voice path sends route 6 to a branch of its own
/// (`cmp ebp, 6; je 0x144de6fbc` here) that makes no send unless the voice
/// has a flag (`+0x5cc` & 0x10), where the PS5 build sends it like any other
/// route. Route 6 only gets this far while the pad speaker plays (otherwise
/// the rewrite above has made it 2), so the `je` becomes a 6-byte `nop`.
const ROUTE6_BRANCH: usize = 0x4de_6bc0;
const ROUTE6_BRANCH_BYTES: [u8; 6] = [0x0f, 0x84, 0xf6, 0x03, 0x00, 0x00];
const NOP6: [u8; 6] = [0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00];
/// The PS5's haptics layers (`LARP_HAPTICS_PS5_LAYERS`, default on). Each
/// frame the category update (`0x14043b7d0`) sets the global audio variable
/// `0x78271aca` (`GlobalVariableList`) to 1.0 when the manager says pad
/// haptics are active (vtable +0x40), else 0: true on PS5, false on the Xbox
/// manager. 22 "if" sounds (type 28: `var >= 1.0 ? a : b`) and 17 variable
/// curves read it, under COLLISIONS (the crash thump), the vehicles' wheel
/// and surface sounds and VEHICLES_BOATS_WATER; with 0 the Xbox plays their
/// `b`, the same layer at -100 dB. While the DualSense's haptics play (the
/// player runs and the haptics setting is on), we make the `jne` after the
/// check a `jmp` to the 1.0 load, so the Xbox build plays the PS5's layers;
/// otherwise the site is the title's own (0, the Xbox's layers), as the PS5
/// sets it only with pad haptics on.
const PS5_LAYERS_GATE: usize = 0x43_b9e0;
const PS5_LAYERS_GATE_BYTES: [u8; 2] = [0x75, 0x06];
const PS5_LAYERS_GATE_PATCH: [u8; 2] = [0xeb, 0x06];
/// The checked gate's address (0: not available or turned off).
static PS5_LAYERS_AT: AtomicUsize = AtomicUsize::new(0);
/// Whether the gate is patched now; the lock orders the writes, the flag
/// lets the player's loop skip the lock when nothing changed.
static PS5_LAYERS_ON: Mutex<bool> = Mutex::new(false);
static PS5_LAYERS_PATCHED: AtomicBool = AtomicBool::new(false);
/// The police radio on the pad speaker (`LARP_DS_POLICE_RADIO`, F10). On
/// PS5 the police radio emitter (Xbox `0xb99f80`; owned by a ped or a
/// vehicle, and heard by the player on foot or in the vehicle) makes its
/// frontend sound (mix group `ScannerFE`) with effect route 6 when the pad
/// speaker is there and the option is on; the Xbox build makes the same
/// sound with the default route. Where the Xbox stores that sound's mix group
/// in its start parameters (`mov word [r12+0x382], ax`, the `ScannerFE` id),
/// a stub of ours does the same and, while the pad speaker plays and the
/// option is on, also puts 6 in their route byte (`+0x394`), as the PS5 does.
/// Route 6 then goes to the `Pad` group, as the phone does. The positional
/// sound (`ScannerPos`) stays in the world, as on PS5.
const RADIO_GROUP_STORE: usize = 0xb9_a3bd;
const RADIO_GROUP_STORE_BYTES: [u8; 9] = [0x66, 0x41, 0x89, 0x84, 0x24, 0x82, 0x03, 0x00, 0x00];
const RADIO_GROUP_STORE_NEXT: usize = RADIO_GROUP_STORE + RADIO_GROUP_STORE_BYTES.len();
/// `mov byte [r12+0x394], 6`: the start parameters' route byte.
const RADIO_ROUTE_STORE: [u8; 9] = [0x41, 0xc6, 0x84, 0x24, 0x94, 0x03, 0x00, 0x00, 0x06];
/// The emitter's update (`fn(emitter, _, owner_is_player: u32, _: u32)`),
/// hooked so that a change of the option restarts a playing radio sound on
/// the new route, as the PS5 does (`0x1910cc` there): the title's own stop
/// (as at `0xb9a142`: the handle at `emitter+0x18`, then `stop(sound, 1,
/// 0x7585d45d)`), after which the update makes the sound again.
const RADIO_UPDATE: usize = 0xb9_9f80;
const RADIO_UPDATE_PROLOGUE: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x08,
    0x04, 0x00, 0x00,
];
const RADIO_SOUND_B: usize = 0x18;
const SOUND_OF_HANDLE: usize = 0x4da_31b0;
const SOUND_OF_HANDLE_PROLOGUE: [u8; 5] = [0x44, 0x0f, 0xb6, 0x41, 0x06];
const SOUND_STOP: usize = 0x95_19a0;
const SOUND_STOP_PROLOGUE: [u8; 6] = [0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const SOUND_STOP_HASH: u32 = 0x7585_d45d;
/// The `Pad` group's channels, in the order of the panner's gains: front
/// left and right, side left and right, centre, LFE. (The title makes groups
/// of six with the same arguments, `ScoreDSP` at `0x145cb2b95`.)
const PAD_CHANNELS: u32 = 6;
/// The centre's index among them, and the gain at which the title's panner
/// folds it into left and right for stereo output (`0x144dad8e6`).
const CENTRE: usize = 4;
const CENTRE_FOLD: f32 = 0.707;
/// The title's output layout (u32), for the log: 0 stereo, 3 5.1, 10 7.1.4
/// (for any other channel count of the default output); 12 is set when an
/// audio option changes (`0x1425af9c2`) and keeps the centre apart too.
const OUTPUT_LAYOUT: usize = 0x9ab_3c74;

/// Samples per channel in a mixer frame.
const FRAME: usize = 256;
/// The mixer's and the controller's rate.
const RATE: u32 = 48_000;
/// Ring capacity in stereo frames (~85 ms); older audio is dropped beyond it.
const RING: usize = 4096;
/// Most frames kept waiting for the player (~43 ms).
const BACKLOG: usize = 2048;
const DEFAULT_GAIN_DB: f32 = 20.0;
const DEFAULT_RUMBLE_MIX: f32 = 0.65;
const LIMITER_KNEE: f32 = 0.75;
const LIMITER_HEADROOM: f32 = 1.0 - LIMITER_KNEE;

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);
static PLAYER_STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static STREAMING: AtomicBool = AtomicBool::new(false);
static LIVE_DISABLED: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Set while the WASAPI player plays on a USB pad's endpoint: Bluetooth
/// pads then leave the ring to it.
static USB_PLAYING: AtomicBool = AtomicBool::new(false);
/// Bluetooth pads taking the ring ([`bt_attach`]): the player, looking for
/// a USB endpoint, then does not empty it.
static BT_SINKS: AtomicUsize = AtomicUsize::new(0);
/// The Bluetooth pad that streams the ring ([`bt_plays`]), by its
/// [`bt_id`]; 0 while none does. One pad takes it all: two taking turns
/// would each get half the frames.
static BT_OWNER: AtomicU64 = AtomicU64::new(0);
static BT_NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Linear gain, as f32 bits.
static GAIN: AtomicU32 = AtomicU32::new(0);
/// Synthesized rumble mix level (`0.0..=1.5`), as f32 bits.
static RUMBLE_MIX: AtomicU32 = AtomicU32::new(0);
/// The motors' request ([`super::Motors`]) for the controller that plays the
/// stream, set by whoever drives that pad's motors ([`set_rumble`]).
static RUMBLE_LEVELS: AtomicU64 = AtomicU64::new(0);
/// Whether channels 1 and 2 (the pad's speaker) play the `Pad` group.
static SPEAKER: AtomicBool = AtomicBool::new(true);
/// Whether the controller's endpoint is playing: route 6 goes to `Pad` only
/// then.
static PLAYING: AtomicBool = AtomicBool::new(false);
/// Wired DualSenses the HID reader has open. Only its reports send channels 1
/// and 2 to the pad's speaker; a pad left to SDL keeps them on the headphone
/// jack, where the phone would be lost.
static SPEAKER_READERS: AtomicUsize = AtomicUsize::new(0);
/// The `Pad` group we made (0: none yet), its index, and the manager it
/// belongs to.
static PAD_GROUP: AtomicUsize = AtomicUsize::new(0);
static PAD_ID: AtomicU32 = AtomicU32::new(0);
static PAD_MANAGER: AtomicUsize = AtomicUsize::new(0);
static PAD_DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Where [`OUTPUT_LAYOUT`] is (0: not this build).
static OUTPUT_LAYOUT_AT: AtomicUsize = AtomicUsize::new(0);
/// Route 6 lookups sent to `Pad`, for the log.
static ROUTED: AtomicU32 = AtomicU32::new(0);
/// The u32 in our page the route rewrite's stub loads (0: not hooked).
static ROUTE_SLOT: AtomicUsize = AtomicUsize::new(0);
/// Whether the police radio is asked for, and the u32 in our page the radio
/// stub tests: 1 while it is and the pad speaker plays, else 0.
static RADIO: AtomicBool = AtomicBool::new(true);
static RADIO_SLOT: AtomicUsize = AtomicUsize::new(0);
/// Bumped whenever [`radio_on`] changes; each emitter restarts its radio
/// sound once per value (`RADIO_SEEN`: emitter -> the value it saw).
static RADIO_GEN: AtomicU32 = AtomicU32::new(0);
static RADIO_WAS_ON: AtomicBool = AtomicBool::new(false);
static RADIO_SEEN: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
/// The hooked update's trampoline, and the title's base (0: not hooked).
static RADIO_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RADIO_BASE: AtomicUsize = AtomicUsize::new(0);
/// Speaker gain, as f32 bits (linear; 0x3f80_0000 is 1.0).
static SPK_GAIN: AtomicU32 = AtomicU32::new(0x3f80_0000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HapticsSetting {
    Off,
    Auto,
    ForceOn,
}

fn parse_haptics_setting(raw: Option<&str>) -> HapticsSetting {
    let Some(val) = raw.map(str::trim) else {
        return HapticsSetting::Auto;
    };
    if val.is_empty() {
        return HapticsSetting::Auto;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return HapticsSetting::Off;
    }
    if val == "1"
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
    {
        return HapticsSetting::ForceOn;
    }
    HapticsSetting::Auto
}

fn parse_rumble_mix(raw: Option<&str>) -> f32 {
    let Some(val) = raw.map(str::trim) else {
        return DEFAULT_RUMBLE_MIX;
    };
    if val.is_empty() {
        return DEFAULT_RUMBLE_MIX;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return 0.0;
    }
    val.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .map_or(DEFAULT_RUMBLE_MIX, |v| v.clamp(0.0, 1.5))
}

#[cfg(windows)]
fn rumble_mix_from_env() -> f32 {
    parse_rumble_mix(std::env::var("LARP_HAPTICS_RUMBLE_MIX").ok().as_deref())
}

/// Whether the USB 4-channel WASAPI DualSense haptics stream is currently active.
/// When true, `playstation.rs` keeps HID rumble emulation flags cleared so
/// DualSense hardware does not mute USB channels 3 and 4.
#[cfg(any(windows, test))]
pub(super) fn is_streaming() -> bool {
    STREAMING.load(Ordering::Acquire) && !LIVE_DISABLED.load(Ordering::Acquire)
}

/// Whether the one wired DualSense the HID reader has open is the only one.
/// The stream plays on the first endpoint Windows lists, and nothing says
/// which of two pads that is: both then keep their own rumble.
#[cfg(any(windows, test))]
pub(super) fn one_wired_reader() -> bool {
    SPEAKER_READERS.load(Ordering::Acquire) == 1
}

/// The game is closing ([`stop`]).
#[cfg(windows)]
pub(super) fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

/// The rumble to mix into the haptics stream. The output that drives the
/// wired DualSense gives it (the HID reader, or SDL's thread when SDL has the
/// pad), not the title's call: so the rumble stays off this pad while the
/// title's request goes to another one, and stops with the strength slider
/// at 0, as the motors' own does.
pub(super) fn set_rumble(request: super::Motors) {
    RUMBLE_LEVELS.store(request.0, Ordering::Relaxed);
}

#[cfg(any(windows, test))]
fn current_rumble() -> (f32, f32) {
    let (low, high) = super::Motors(RUMBLE_LEVELS.load(Ordering::Relaxed)).speeds();
    (
        f32::from(low) / f32::from(u16::MAX),
        f32::from(high) / f32::from(u16::MAX),
    )
}

/// C1-continuous soft-knee limiter: transparent for `|x| <= 0.75`, smoothly
/// saturating asymptotically into `(-1.0, 1.0)` above the knee to prevent
/// flat-top clipping buzz on DualSense VCM actuators.
pub(super) fn soft_limit(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let a = x.abs();
    if a <= LIMITER_KNEE {
        x
    } else {
        let y = LIMITER_KNEE + LIMITER_HEADROOM * ((a - LIMITER_KNEE) / LIMITER_HEADROOM).tanh();
        y.copysign(x)
    }
}

/// Band-limited stereo VCM waveform synthesizer that fuses `SetRumbleState`
/// scalar levels into the 48 kHz DualSense audio haptics stream, sidechain-ducked
/// when native `PadHaptics` is loud so both play simultaneously without touching
/// the DualSense HID rumble mux.
pub(super) struct RumbleSynth {
    phase_low: f32,
    phase_high: f32,
    phase_high2: f32,
    env_low: f32,
    env_high: f32,
    pad_env: f32,
}

impl RumbleSynth {
    pub(super) fn new() -> Self {
        Self {
            phase_low: 0.0,
            phase_high: 0.0,
            phase_high2: 0.0,
            env_low: 0.0,
            env_high: 0.0,
            pad_env: 0.0,
        }
    }

    pub(super) fn is_active(&self, target_low: f32, target_high: f32, mix: f32) -> bool {
        mix > 0.0
            && (target_low > 0.0
                || target_high > 0.0
                || self.env_low >= 1e-4
                || self.env_high >= 1e-4)
    }

    /// Mixes one stereo 48 kHz `PadHaptics` frame (before `pad_gain`) with
    /// synthesized rumble. Plain `PadHaptics` (when `mix <= 0` or rumble is
    /// idle) uses stock `[-1.0, 1.0]` clamping; active fused frames use
    /// [`soft_limit`] so additive rumble does not hard-clip.
    pub(super) fn process_frame(
        &mut self,
        pad: [f32; 2],
        pad_gain: f32,
        target_low: f32,
        target_high: f32,
        mix: f32,
    ) -> [f32; 2] {
        // 1-pole smoothing coefficients at 48 kHz: ~4 ms attack, ~18 ms release.
        const ATTACK: f32 = 0.005_195;
        const RELEASE: f32 = 0.001_157;
        const PAD_ATTACK: f32 = 0.010_363;
        const PAD_RELEASE: f32 = 0.000_417;

        let c_low = if target_low > self.env_low {
            ATTACK
        } else {
            RELEASE
        };
        let c_high = if target_high > self.env_high {
            ATTACK
        } else {
            RELEASE
        };
        self.env_low += (target_low - self.env_low) * c_low;
        self.env_high += (target_high - self.env_high) * c_high;
        if self.env_low < 1e-5 && target_low == 0.0 {
            self.env_low = 0.0;
        }
        if self.env_high < 1e-5 && target_high == 0.0 {
            self.env_high = 0.0;
        }

        let pad_l = pad[0] * pad_gain;
        let pad_r = pad[1] * pad_gain;
        let pad_mag = pad_l.abs().max(pad_r.abs());
        let c_pad = if pad_mag > self.pad_env {
            PAD_ATTACK
        } else {
            PAD_RELEASE
        };
        self.pad_env += (pad_mag - self.pad_env) * c_pad;

        if mix <= 0.0 || (self.env_low < 1e-4 && self.env_high < 1e-4) {
            return [pad_l.clamp(-1.0, 1.0), pad_r.clamp(-1.0, 1.0)];
        }

        // Duck synthesized rumble down to 35% when native PadHaptics is already strong
        // so authored PS5 haptic transients remain crisp.
        let duck = 1.0 - 0.65 * (self.pad_env / 0.35).clamp(0.0, 1.0);
        let inv_rate = 1.0 / RATE as f32;

        // Low-frequency actuator carrier (52..68 Hz body + 2nd harmonic).
        let f_low = 52.0 + 16.0 * self.env_low;
        self.phase_low = (self.phase_low + f_low * inv_rate).fract();
        let w_low =
            ((TAU * self.phase_low).sin() + 0.30 * (2.0 * TAU * self.phase_low).sin()) * 0.78;

        // High-frequency actuator carrier (145..185 Hz texture + 1.62x overtone).
        let f_high = 145.0 + 40.0 * self.env_high;
        self.phase_high = (self.phase_high + f_high * inv_rate).fract();
        self.phase_high2 = (self.phase_high2 + (f_high * 1.62) * inv_rate).fract();
        let w_high = ((TAU * self.phase_high).sin() + 0.28 * (TAU * self.phase_high2).sin()) * 0.78;

        let s_low = self.env_low * w_low;
        let s_high = self.env_high * w_high;
        let scale = mix * duck;
        // Left-weighted low motor, right-weighted high motor.
        let synth_l = (s_low * 1.0 + s_high * 0.80) * scale;
        let synth_r = (s_low * 0.85 + s_high * 1.0) * scale;

        [soft_limit(pad_l + synth_l), soft_limit(pad_r + synth_r)]
    }
}

/// Stateful linear resampler for endpoints whose Windows shared-mode mix rate
/// differs from 48 kHz (bypassed when `rate == 48_000`).
pub(super) struct Resampler {
    step: f64,
    pos: f64,
    prev: [f32; 2],
    has_prev: bool,
}

impl Resampler {
    pub(super) fn new(out_rate: u32) -> Self {
        let step = if out_rate == 0 {
            1.0
        } else {
            f64::from(RATE) / f64::from(out_rate)
        };
        Self {
            step,
            pos: 0.0,
            prev: [0.0; 2],
            has_prev: false,
        }
    }

    /// Resamples `input` (at 48 kHz) into `out` (at `out_rate`), returning the
    /// number of output frames written.
    pub(super) fn process(&mut self, input: &[[f32; 2]], out: &mut [[f32; 2]]) -> usize {
        if input.is_empty() || out.is_empty() {
            return 0;
        }
        let mut written = 0;
        while written < out.len() {
            let idx = self.pos.floor() as isize;
            if idx >= input.len() as isize {
                break;
            }
            let frac = (self.pos - idx as f64) as f32;
            let a = if idx < 0 {
                if self.has_prev { self.prev } else { input[0] }
            } else {
                input[idx as usize]
            };
            let next_idx = idx + 1;
            let b = if next_idx < 0 {
                a
            } else if (next_idx as usize) < input.len() {
                input[next_idx as usize]
            } else {
                break;
            };
            out[written] = [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac];
            written += 1;
            self.pos += self.step;
        }
        self.prev = input[input.len() - 1];
        self.has_prev = true;
        self.pos = (self.pos - input.len() as f64).max(-1.0);
        written
    }
}

/// Stereo frames from the mixer to the player.
struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
    /// For the log: mixer frames seen, frames dropped, peak before gain.
    frames: u64,
    dropped: u64,
    peak: f32,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
            frames: 0,
            dropped: 0,
            peak: 0.0,
        }
    }

    fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        for (&l, &r) in left.iter().zip(right) {
            if self.len == cap {
                self.start = (self.start + 1) % cap;
                self.len -= 1;
                self.dropped += 1;
            }
            self.data[(self.start + self.len) % cap] = [l, r];
            self.len += 1;
            self.peak = self.peak.max(l.abs()).max(r.abs());
        }
        self.frames += 1;
    }

    /// Takes up to `out.len()` frames; returns how many.
    fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.data[(self.start + i) % cap];
        }
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    /// Drops the oldest frames beyond `max`, so latency stays bounded when
    /// the mixer runs a little faster than the controller.
    fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
            self.dropped += extra as u64;
        }
    }

    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

static RING_STATE: Mutex<Option<Ring>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Ring>> {
    RING_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `Pad` group's frames, folded to stereo, for the speaker.
static SPEAKER_RING: Mutex<Option<Ring>> = Mutex::new(None);

fn lock_speaker() -> std::sync::MutexGuard<'static, Option<Ring>> {
    SPEAKER_RING.lock().unwrap_or_else(|e| e.into_inner())
}

fn clear_rings() {
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
    if let Some(ring) = lock_speaker().as_mut() {
        ring.clear();
    }
}

/// Fills `out`, an interleaved buffer of `channels` channels: `haptics`
/// (stereo, before gain) on channels 3 and 4 (the actuators) at `gain`,
/// `speaker` on channels 1 and 2 (the pad's speaker, or a headset plugged
/// into it) at `speaker_gain`. Frames past the end of either are silence, as
/// is every other channel.
fn interleave(
    haptics: &[[f32; 2]],
    speaker: &[[f32; 2]],
    gain: f32,
    speaker_gain: f32,
    channels: usize,
    out: &mut [f32],
) {
    out.fill(0.0);
    if channels < 4 {
        return;
    }
    for (i, o) in out.chunks_exact_mut(channels).enumerate() {
        if let Some(frame) = speaker.get(i) {
            o[0] = (frame[0] * speaker_gain).clamp(-1.0, 1.0);
            o[1] = (frame[1] * speaker_gain).clamp(-1.0, 1.0);
        }
        if let Some(frame) = haptics.get(i) {
            o[2] = (frame[0] * gain).clamp(-1.0, 1.0);
            o[3] = (frame[1] * gain).clamp(-1.0, 1.0);
        }
    }
}

/// The actuator gain's range in dB, for the variable and the F10 row alike.
const GAIN_DB_RANGE: std::ops::RangeInclusive<f32> = -24.0..=24.0;

/// The linear actuator gain for `db`, clamped to [`GAIN_DB_RANGE`]; `None`
/// for NaN or an infinity.
fn linear_gain(db: f32) -> Option<f32> {
    db.is_finite().then(|| 10f32.powf(db.clamp(*GAIN_DB_RANGE.start(), *GAIN_DB_RANGE.end()) / 20.0))
}

/// The start gain from `LARP_HAPTICS_GAIN_DB`'s text: [`DEFAULT_GAIN_DB`]
/// when it is unset or not a number, and clamped like the F10 row, so a
/// value such as `40` cannot turn every effect into a clipped full-strength
/// buzz.
fn gain_from_text(text: Option<&str>) -> f32 {
    let db = text.and_then(|v| v.trim().parse::<f32>().ok()).filter(|db| db.is_finite());
    if let Some(db) = db.filter(|db| !GAIN_DB_RANGE.contains(db)) {
        tracing::warn!(db, "LARP_HAPTICS_GAIN_DB is outside -24..+24 dB; clamped");
    }
    db.and_then(linear_gain).unwrap_or_else(|| 10f32.powf(DEFAULT_GAIN_DB / 20.0))
}

fn gain_from_env() -> f32 {
    gain_from_text(std::env::var("LARP_HAPTICS_GAIN_DB").ok().as_deref())
}

/// The pad speaker's gain range in dB: the launcher's row and the live setter
/// ([`set_speaker_gain_db`]). Louder than +6 dB clips the speaker's loudest
/// sounds.
const SPEAKER_GAIN_DB_RANGE: std::ops::RangeInclusive<f32> = -24.0..=6.0;

/// Linear gain for the pad's speaker channels from `LARP_DS_SPEAKER_GAIN_DB`'s
/// text. Default unity: the submix already peaks near -5 dBFS, so the actuator
/// default (+20 dB) would clip the loudest events on the speaker. Clamped to
/// [`SPEAKER_GAIN_DB_RANGE`], with a warning, as the environment can go past
/// the launcher's range.
fn speaker_gain_from_text(text: Option<&str>) -> f32 {
    let db = text
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|db| db.is_finite());
    if let Some(db) = db.filter(|db| !SPEAKER_GAIN_DB_RANGE.contains(db)) {
        tracing::warn!(db, "LARP_DS_SPEAKER_GAIN_DB is outside -24..+6 dB; clamped");
    }
    let db = db
        .unwrap_or(0.0)
        .clamp(*SPEAKER_GAIN_DB_RANGE.start(), *SPEAKER_GAIN_DB_RANGE.end());
    10f32.powf(db / 20.0)
}

fn speaker_gain_from_env() -> f32 {
    speaker_gain_from_text(std::env::var("LARP_DS_SPEAKER_GAIN_DB").ok().as_deref())
}

/// The `PadHaptics` group, once the title has made it.
///
/// # Safety
/// The title's image is mapped at `base`.
unsafe fn pad_haptics_group(base: usize) -> Option<usize> {
    // SAFETY: globals of the mapped image; the manager and its groups are the
    // title's, alive while its mixer runs.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let id = std::ptr::read_volatile((base + PAD_HAPTICS_ID) as *const u16);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (id != 0xffff && u32::from(id) < count && groups != 0)
            .then(|| groups + usize::from(id) * GROUP_SIZE)
    }
}

/// In front of the mixer's per-group output step.
unsafe extern "system" fn output_step(group: usize) -> usize {
    #[cfg(all(windows, feature = "diagnostics"))]
    // SAFETY: the displaced prologue reads this live group's output object.
    unsafe {
        cadence::observe(group);
    }
    let feedback = super::Feedback::current();
    if ACTIVE.load(Ordering::Relaxed) {
        let base = IMAGE.load(Ordering::Relaxed);
        // SAFETY: the title's group, on its mixer thread, after the frame's mix and effects.
        unsafe {
            if pad_haptics_group(base) == Some(group) {
                // The strength slider at 0 mutes the haptics only.
                if feedback.enabled() {
                    take(
                        group,
                        &RING_STATE,
                        Some(feedback),
                        &DESCRIBED,
                        "haptics: first PadHaptics frame",
                    );
                }
            } else if group != 0 && PAD_GROUP.load(Ordering::Relaxed) == group {
                take(
                    group,
                    &SPEAKER_RING,
                    None,
                    &PAD_DESCRIBED,
                    "haptics: first Pad (speaker) frame",
                );
            }
        }
    }
    let original = TRAMPOLINE.load(Ordering::Relaxed);
    // SAFETY: our trampoline executes the displaced prologue and jumps back.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> usize>(original)(group)
    }
}

/// The title's stereo fold of its 5.1 channels (`0x144dad8e6`): each front
/// with its side, and the centre at [`CENTRE_FOLD`] on both. The LFE is left
/// out, as there. `None` is a channel the group has no buffer for.
fn fold(
    [front_left, front_right, side_left, side_right, centre]: [Option<&[f32]>; CENTRE + 1],
) -> [[f32; FRAME]; 2] {
    let side = |front: Option<&[f32]>, side: Option<&[f32]>| {
        std::array::from_fn(|i| {
            let at = |channel: Option<&[f32]>| channel.map_or(0.0, |c| c[i]);
            at(front) + at(side) + CENTRE_FOLD * at(centre)
        })
    };
    [side(front_left, side_left), side(front_right, side_right)]
}

/// Copies the group's frame into `ring`: a one-channel group on both sides,
/// one with a centre folded to stereo ([`fold`]).
///
/// # Safety
/// `group` is one of the title's groups, during its output step.
unsafe fn take(
    group: usize,
    ring: &Mutex<Option<Ring>>,
    feedback: Option<super::Feedback>,
    described: &AtomicBool,
    what: &str,
) {
    // SAFETY: fields of the title's group; its buffers hold FRAME floats each.
    unsafe {
        let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
        let buffers = (group + GROUP_BUFFERS) as *const *const f32;
        if LOG.load(Ordering::Relaxed) && !described.swap(true, Ordering::Relaxed) {
            tracing::info!(
                group = format_args!("{group:#x}"),
                channels,
                output = format_args!(
                    "{:#x}",
                    std::ptr::read_volatile((group + GROUP_OUTPUT) as *const usize)
                ),
                sends = std::ptr::read_volatile((group + GROUP_SENDS) as *const u32),
                // Fewer than `channels`: the title's pool of buffers was out.
                buffers = (0..channels.min(BUFFERS_MAX))
                    .filter(|&i| !(*buffers.add(i)).is_null())
                    .count(),
                "{what}"
            );
        }
        if channels == 0 {
            return;
        }
        // Asked below only for channels the group has; the title leaves one
        // without a buffer when its pool is out.
        let channel = |i: usize| {
            let buffer = *buffers.add(i);
            (!buffer.is_null()).then(|| std::slice::from_raw_parts(buffer, FRAME))
        };
        let folded;
        let (left, right) = if channels > CENTRE {
            folded = fold(std::array::from_fn(channel));
            (&folded[0][..], &folded[1][..])
        } else {
            let left = channel(0);
            let right = if channels >= 2 { channel(1) } else { left };
            let (Some(left), Some(right)) = (left, right) else {
                return;
            };
            (left, right)
        };
        // Asked again under the lock: `clear_pending` empties the ring after
        // a mute, and a frame taken before it must not land there later.
        if let Some(ring) = ring.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
            && feedback.is_none_or(super::Feedback::allows)
        {
            ring.push(left, right);
        }
    }
}

/// Where `PadHaptics`'s maker tail-calls `register_group(manager, group)`:
/// does that, then makes the `Pad` group as the PS5 build does (once per
/// manager; only when the manager has room for it).
///
/// # Safety
/// Called by the title's audio set-up in place of `register_group`.
unsafe extern "system" fn after_pad_haptics(manager: usize, group: usize) -> usize {
    let base = IMAGE.load(Ordering::Relaxed);
    // SAFETY: the title's function, with the arguments it was going to get.
    let result = unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize) -> usize>(
            base + REGISTER_GROUP,
        )(manager, group)
    };
    // SAFETY: the title's manager, during its audio set-up.
    unsafe { make_pad_group(base, manager) };
    result
}

/// Makes the `Pad` group and registers it like `PadHaptics`. The PS5's is
/// mono; ours has the 5.1 channels, because the Xbox build's panner puts its
/// sounds on the centre unless the output is stereo (see the module header).
///
/// # Safety
/// `manager` is the title's mix group manager, during its audio set-up.
unsafe fn make_pad_group(base: usize, manager: usize) {
    if manager == 0 || PAD_MANAGER.swap(manager, Ordering::AcqRel) == manager {
        return;
    }
    // SAFETY: fields of the title's manager.
    unsafe {
        let capacity = std::ptr::read_volatile((manager + GROUP_CAPACITY) as *const u32);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let registered = std::ptr::read_volatile((manager + REGISTERED_COUNT) as *const i32);
        if count >= capacity || !(0..REGISTERED_MAX).contains(&registered) {
            tracing::warn!(
                count,
                capacity,
                registered,
                "haptics: no room for the Pad group; the pad speaker's sounds stay on the TV"
            );
            return;
        }
        let create = std::mem::transmute::<
            usize,
            unsafe extern "system" fn(usize, *const u8, u32, u8, u8, i32) -> usize,
        >(base + CREATE_GROUP);
        let group = create(manager, c"Pad".as_ptr().cast(), PAD_CHANNELS, 1, 0, -1);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        if group == 0
            || groups == 0
            || group < groups
            || !(group - groups).is_multiple_of(GROUP_SIZE)
        {
            tracing::warn!("haptics: the title did not make the Pad group");
            return;
        }
        let register = std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize) -> usize>(
            base + REGISTER_GROUP,
        );
        register(manager, group);
        let id = ((group - groups) / GROUP_SIZE) as u32;
        PAD_ID.store(id, Ordering::Relaxed);
        PAD_GROUP.store(group, Ordering::Release);
        refresh_route_six();
        tracing::info!(
            id,
            group = format_args!("{group:#x}"),
            "haptics: made the Pad group (route 6, the pad speaker's sounds)"
        );
    }
}

/// The title's output layout now ([`OUTPUT_LAYOUT`]), for the log.
fn output_layout() -> Option<u32> {
    let at = OUTPUT_LAYOUT_AT.load(Ordering::Relaxed);
    // SAFETY: an aligned u32 in the mapped image's data (checked when the
    // address was stored), which the title's mixer writes; it is only logged.
    (at != 0).then(|| unsafe { std::ptr::read_volatile(at as *const u32) })
}

/// Whether the pad speaker plays the `Pad` group now.
pub(super) fn speaker_live() -> bool {
    ACTIVE.load(Ordering::Relaxed)
        && PLAYING.load(Ordering::Relaxed)
        && SPEAKER_READERS.load(Ordering::Relaxed) != 0
        && SPEAKER.load(Ordering::Relaxed)
        && PAD_GROUP.load(Ordering::Acquire) != 0
}

/// The HID reader has a wired DualSense open, and can send its channels 1 and
/// 2 to the speaker, until the guard goes.
#[cfg(any(windows, test))]
pub(super) fn speaker_reader() -> SpeakerReader {
    SPEAKER_READERS.fetch_add(1, Ordering::AcqRel);
    refresh_route_six();
    SpeakerReader
}

#[cfg(any(windows, test))]
pub(super) struct SpeakerReader;

#[cfg(any(windows, test))]
impl Drop for SpeakerReader {
    fn drop(&mut self) {
        SPEAKER_READERS.fetch_sub(1, Ordering::AcqRel);
        refresh_route_six();
    }
}

/// The route the voice path keeps for route 6: 6 while the pad speaker
/// plays, else 2, the Xbox build's own rewrite.
fn route_six() -> u32 {
    if speaker_live() { 6 } else { 2 }
}

/// Puts [`route_six`] where the rewrite's stub reads it. Called whenever
/// what it depends on may have changed.
fn refresh_route_six() {
    let slot = ROUTE_SLOT.load(Ordering::Acquire);
    if slot != 0 {
        // SAFETY: an aligned u32 in our own page, alive for the process; the
        // title's mixer only reads it.
        unsafe { (*(slot as *const AtomicU32)).store(route_six(), Ordering::Relaxed) };
    }
    let slot = RADIO_SLOT.load(Ordering::Acquire);
    if slot != 0 {
        // SAFETY: as above.
        unsafe { (*(slot as *const AtomicU32)).store(u32::from(radio_on()), Ordering::Relaxed) };
    }
    let on = radio_on();
    if RADIO_WAS_ON.swap(on, Ordering::Relaxed) != on {
        RADIO_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether `emitter` has to restart its radio sound for generation `generation`,
/// noting that it has. Keeps at most 64 emitters (the oldest go first).
fn radio_needs_restart(seen: &mut Vec<(usize, u32)>, emitter: usize, generation: u32) -> bool {
    if generation == 0 {
        return false;
    }
    if let Some(entry) = seen.iter_mut().find(|(e, _)| *e == emitter) {
        if entry.1 == generation {
            return false;
        }
        entry.1 = generation;
        return true;
    }
    if seen.len() >= 64 {
        seen.remove(0);
    }
    seen.push((emitter, generation));
    true
}

/// The emitter's update, ours: restarts its radio sound if the option (or
/// the speaker) changed since it last ran, then runs the title's.
extern "system" fn radio_update(emitter: usize, a: usize, b: usize, c: usize) -> usize {
    let generation = RADIO_GEN.load(Ordering::Relaxed);
    let restart = emitter != 0
        && radio_needs_restart(
            &mut RADIO_SEEN.lock().unwrap_or_else(|e| e.into_inner()),
            emitter,
            generation,
        );
    let base = RADIO_BASE.load(Ordering::Acquire);
    if restart && base != 0 {
        // SAFETY: the title's own handle lookup and stop, called as the
        // emitter's update calls them, on the thread running the update.
        unsafe {
            let sound_of: extern "system" fn(usize) -> usize =
                std::mem::transmute(base + SOUND_OF_HANDLE);
            let stop: extern "system" fn(usize, u8, u32) = std::mem::transmute(base + SOUND_STOP);
            let sound = sound_of(emitter + RADIO_SOUND_B);
            if sound != 0 {
                stop(sound, 1, SOUND_STOP_HASH);
                tracing::info!(
                    emitter = format_args!("{emitter:#x}"),
                    "haptics: police radio restarted on its new route"
                );
            }
        }
    }
    // SAFETY: the trampoline to the title's update (set before the hook).
    let original: extern "system" fn(usize, usize, usize, usize) -> usize =
        unsafe { std::mem::transmute(RADIO_ORIGINAL.load(Ordering::Acquire)) };
    original(emitter, a, b, c)
}

/// Whether the police radio's sound is made on route 6 now.
fn radio_on() -> bool {
    RADIO.load(Ordering::Relaxed) && speaker_live()
}

/// A default-on switch (`LARP_DS_SPEAKER`, `LARP_DS_POLICE_RADIO`,
/// `LARP_HAPTICS_PS5_LAYERS`): unset or empty is on; `0`/`off`/`false`/`no`
/// is off; `1`/`on`/`true`/`yes` is on; any other word is on, with a warning,
/// so a typo doesn't turn a feature off unnoticed.
fn on_unless_off(name: &str, raw: Option<&str>) -> bool {
    let v = raw.map_or("", str::trim);
    let is = |words: &[&str]| words.iter().any(|w| v.eq_ignore_ascii_case(w));
    if is(&["0", "off", "false", "no"]) {
        return false;
    }
    if !v.is_empty() && !is(&["1", "on", "true", "yes"]) {
        tracing::warn!(value = v, "{name} is not an on/off word; read as on");
    }
    true
}

/// `LARP_DS_POLICE_RADIO` / the F10 row: on unless `0`/`off`/`false`/`no`.
fn parse_radio(raw: &str) -> bool {
    on_unless_off("LARP_DS_POLICE_RADIO", Some(raw))
}

/// Turns the police radio on the pad speaker on or off (F10, at once). The
/// radio's sound takes the new route the next time the title makes it.
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_police_radio(on: &str) {
    RADIO.store(parse_radio(on), Ordering::Relaxed);
    refresh_route_six();
}

/// The radio stub, at `at`: the store it replaces, then the route store if
/// the u32 at `flag` is set, then a jump to `back`.
fn radio_stub(at: usize, flag: usize, back: usize) -> Option<[u8; 44]> {
    let disp = i32::try_from(flag as i64 - (at + 19) as i64).ok()?;
    let mut c = [0u8; 44];
    // 0: mov word [r12+0x382], ax
    c[0..9].copy_from_slice(&RADIO_GROUP_STORE_BYTES);
    // 9: test dword ptr [rip+flag], 1; 19: je 30
    c[9..11].copy_from_slice(&[0xf7, 0x05]);
    c[11..15].copy_from_slice(&disp.to_le_bytes());
    c[15..19].copy_from_slice(&1u32.to_le_bytes());
    c[19..21].copy_from_slice(&[0x74, 30 - 21]);
    // 21: mov byte [r12+0x394], 6
    c[21..30].copy_from_slice(&RADIO_ROUTE_STORE);
    // 30: jmp [rip+0]; dq back
    c[30..32].copy_from_slice(&[0xff, 0x25]);
    c[36..44].copy_from_slice(&(back as u64).to_le_bytes());
    Some(c)
}

/// Route 6 of the title's route switch, in place of its `return 0`: the
/// `Pad` group while the controller plays it, else 0 as before. Reached by
/// the switch's `jmp` with the caller's return address on the stack, so it
/// returns to the caller as the switch would.
extern "system" fn speaker_route(_engine: usize, _route: u32, _flag: u32) -> i32 {
    if speaker_live() {
        ROUTED.fetch_add(1, Ordering::Relaxed);
        PAD_ID.load(Ordering::Relaxed) as i32
    } else {
        0
    }
}

/// Starts the WASAPI player thread and enables ring capture once (at startup
/// when a PlayStation pad is present or `LARP_DS_HAPTICS=1`, or later when a
/// PlayStation pad connects after launch).
#[cfg(windows)]
fn start_player() {
    if STOPPING.load(Ordering::Acquire) || PLAYER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    *lock() = Some(Ring::new(RING));
    *lock_speaker() = Some(Ring::new(RING));
    ACTIVE.store(true, Ordering::Release);
    if let Err(e) = std::thread::Builder::new()
        .name("larp-haptics".into())
        .spawn(player::run)
    {
        ACTIVE.store(false, Ordering::Release);
        PLAYER_STARTED.store(false, Ordering::Release);
        tracing::warn!(error = %e, "haptics: the player thread did not start");
        return;
    }
    tracing::info!(
        gain_db = format_args!(
            "{:.1}",
            20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10()
        ),
        speaker = SPEAKER.load(Ordering::Relaxed),
        police_radio = RADIO.load(Ordering::Relaxed),
        log = LOG.load(Ordering::Relaxed),
        "haptics: PadHaptics goes to the DualSense's actuators, the Pad group (route 6) to its speaker (LARP_DS_HAPTICS, LARP_DS_SPEAKER, LARP_HAPTICS_GAIN_DB, LARP_DS_SPEAKER_GAIN_DB, LARP_HAPTICS_LOG)"
    );
}

#[cfg(windows)]
static WAKE_SEQ: Mutex<u64> = Mutex::new(0);
#[cfg(windows)]
static WAKE: Condvar = Condvar::new();

#[cfg(windows)]
fn wake_seq() -> u64 {
    *WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn wake_player() {
    let mut seq = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *seq = seq.wrapping_add(1);
    WAKE.notify_all();
}

#[cfg(windows)]
fn wait_for_retry(since_seq: u64, timeout: std::time::Duration) {
    let guard = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = WAKE.wait_timeout_while(guard, timeout, |seq| {
        *seq == since_seq && !STOPPING.load(Ordering::Acquire)
    });
}

/// Called by [`super::playstation`] when a PlayStation pad connects after
/// launch so USB PadHaptics starts automatically even if the pad was asleep or
/// unplugged at startup, and wakes an already-running player thread immediately
/// on USB replug instead of waiting out the 3-second retry sleep.
#[cfg(windows)]
pub(super) fn on_playstation_connected() {
    if HOOKED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
    {
        start_player();
        wake_player();
    }
}

/// Whether a Bluetooth pad should stream the ring now: the hook is in,
/// capture is on (`LARP_DS_HAPTICS`, the F10 menu) and the game is not
/// closing.
pub(super) fn bt_enabled() -> bool {
    HOOKED.load(Ordering::Acquire)
        && ACTIVE.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire)
}

/// A Bluetooth pad starts taking the ring; [`bt_detach`] when it stops.
pub(super) fn bt_attach() {
    BT_SINKS.fetch_add(1, Ordering::AcqRel);
}

/// The Bluetooth pad `id` stops taking the ring, and gives up the stream
/// if it had it.
pub(super) fn bt_detach(id: u64) {
    let _ = BT_SINKS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    let _ = BT_OWNER.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire);
}

/// A new id for a Bluetooth pad's connection (never 0).
pub(super) fn bt_id() -> u64 {
    BT_NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Whether the Bluetooth pad `id` streams the ring now: [`bt_enabled`], no
/// USB pad is playing it, and no other Bluetooth pad has the stream (the
/// first to ask takes it). A pad that does not stream keeps its own rumble.
pub(super) fn bt_plays(id: u64) -> bool {
    bt_enabled() && !USB_PLAYING.load(Ordering::Acquire) && take_turn(&BT_OWNER, id)
}

/// Whether `id` holds `owner`, taking it when no one does.
fn take_turn(owner: &AtomicU64, id: u64) -> bool {
    match owner.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(held) => held == id,
    }
}

/// Takes up to `out.len()` frames of the submix for a Bluetooth pad (after
/// dropping all but the newest [`BACKLOG`]); none while the USB player
/// plays them.
pub(super) fn bt_take(out: &mut [[f32; 2]]) -> usize {
    if USB_PLAYING.load(Ordering::Acquire) {
        return 0;
    }
    let mut guard = lock();
    let Some(ring) = guard.as_mut() else {
        return 0;
    };
    ring.trim(BACKLOG);
    ring.pop_into(out)
}

/// The haptic sounds' gain (`LARP_HAPTICS_GAIN_DB`, the F10 menu), linear.
pub(super) fn gain() -> f32 {
    f32::from_bits(GAIN.load(Ordering::Relaxed))
}

/// Whether `LARP_HAPTICS_LOG` asked for the periodic haptics lines.
pub(super) fn log_enabled() -> bool {
    LOG.load(Ordering::Relaxed)
}

/// VODKA: the Bluetooth stream's gain, linear: `LARP_DS_BT_GAIN_DB` when it
/// is a number (clamped to -24..+24 dB like the actuator gain), else the
/// actuators' [`gain`]. Over Bluetooth the pad drives its actuators from its
/// battery, and #3351 was only tried at the old +8 dB there.
pub(super) fn bt_gain() -> f32 {
    static BT_GAIN: std::sync::LazyLock<Option<f32>> = std::sync::LazyLock::new(|| {
        let text = std::env::var("LARP_DS_BT_GAIN_DB").ok();
        let linear = bt_gain_from_text(text.as_deref());
        if let Some(linear) = linear {
            tracing::info!(
                db = 20.0 * linear.log10(),
                "haptics: Bluetooth stream gain from LARP_DS_BT_GAIN_DB"
            );
        }
        linear
    });
    (*BT_GAIN).unwrap_or_else(gain)
}

/// `LARP_DS_BT_GAIN_DB`'s text as a linear gain, clamped like the actuator
/// gain; `None` (follow the actuators) when it is unset or not a number.
fn bt_gain_from_text(text: Option<&str>) -> Option<f32> {
    text.and_then(|v| v.trim().parse::<f32>().ok())
        .and_then(linear_gain)
}

/// VODKA: whether a Bluetooth DualSense may stream the haptics at all
/// (`LARP_DS_BT_HAPTICS`, read once). Unset, it follows `LARP_DS_HAPTICS`;
/// `0`/`off` keeps every Bluetooth pad on its own rumble reports, with no
/// stream and no writer thread, as before the Bluetooth stream was ported.
pub(super) fn bt_allowed() -> bool {
    static ALLOWED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        let allowed = bt_allowed_from(std::env::var("LARP_DS_BT_HAPTICS").ok().as_deref());
        if !allowed {
            tracing::info!(
                "haptics: Bluetooth stream disabled by LARP_DS_BT_HAPTICS=0; a Bluetooth DualSense keeps its own rumble"
            );
        }
        allowed
    });
    *ALLOWED
}

/// `LARP_DS_BT_HAPTICS`'s text: only an explicit off turns the stream off.
fn bt_allowed_from(raw: Option<&str>) -> bool {
    parse_haptics_setting(raw) != HapticsSetting::Off
}

/// VODKA: `LARP_DS_BT_HAPTICS=1` (on/true/yes): stream to a Bluetooth
/// DualSense even when its link looks too slow for it at connect. The guard
/// that stops a stream the link cannot carry still applies.
pub(super) fn bt_forced() -> bool {
    static FORCED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        parse_haptics_setting(std::env::var("LARP_DS_BT_HAPTICS").ok().as_deref())
            == HapticsSetting::ForceOn
    });
    *FORCED
}

/// Updates the USB actuator gain live in dB (clamped to `-24..=24` dB).
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_gain_db(db: f32) {
    if let Some(linear) = linear_gain(db) {
        GAIN.store(linear.to_bits(), Ordering::Relaxed);
    }
}

/// Turns the pad speaker on or off, live from the F10 menu (`1` or `0`, as
/// `LARP_DS_SPEAKER`). Off: the speaker's sounds (phone, ...) go to the TV
/// at their next route lookup, as on the Xbox build, and the speaker plays
/// nothing; a playing police radio is restarted on its default route, so it
/// goes to the TV like the speaker's other sounds (`radio_update`).
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_speaker(mode: &str) {
    SPEAKER.store(
        on_unless_off("LARP_DS_SPEAKER", Some(mode)),
        Ordering::Relaxed,
    );
    refresh_route_six();
}

/// Updates the pad speaker's gain live in dB (clamped to [`SPEAKER_GAIN_DB_RANGE`]):
/// every sound it plays (phone, police radio, ...).
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_speaker_gain_db(db: f32) {
    if !db.is_finite() {
        return;
    }
    let db = db.clamp(*SPEAKER_GAIN_DB_RANGE.start(), *SPEAKER_GAIN_DB_RANGE.end());
    SPK_GAIN.store(10f32.powf(db / 20.0).to_bits(), Ordering::Relaxed);
}

/// Whether the PadHaptics mixer hook is installed (so live toggling is available).
#[cfg(windows)]
pub(super) fn is_hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Applies a live USB PadHaptics mode (`"0"`, `"1"`, or `"auto"`) from the F10
/// menu. Returns `true` if applied immediately, or `false` if the mixer hook
/// was disabled at startup (requires restart).
#[cfg(windows)]
#[allow(dead_code)] // live F10 setting in LarpCity; VODKA sets it at start
pub(super) fn set_live_mode(mode: &str) -> bool {
    if !HOOKED.load(Ordering::Acquire) || STOPPING.load(Ordering::Acquire) {
        return false;
    }
    match parse_haptics_setting(Some(mode)) {
        HapticsSetting::Off => {
            LIVE_DISABLED.store(true, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            clear_rings();
        }
        HapticsSetting::ForceOn => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if PLAYER_STARTED.load(Ordering::Acquire) {
                ACTIVE.store(true, Ordering::Release);
            } else {
                start_player();
            }
        }
        HapticsSetting::Auto => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if super::playstation::present() {
                if PLAYER_STARTED.load(Ordering::Acquire) {
                    ACTIVE.store(true, Ordering::Release);
                } else {
                    start_player();
                }
            } else {
                ACTIVE.store(false, Ordering::Release);
                clear_rings();
            }
        }
    }
    refresh_route_six();
    sync_ps5_layers();
    true
}

/// Drop mixed audio without tearing down the controller or overriding the
/// user's choice of haptics backend.
pub(super) fn clear_pending() {
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
}

/// Stops ring capture and signals the WASAPI player thread to stop on exit.
/// Safe and idempotent when called repeatedly or when haptics was never started.
#[cfg(windows)]
pub(super) fn stop() {
    STOPPING.store(true, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    STREAMING.store(false, Ordering::Release);
    RUMBLE_LEVELS.store(0, Ordering::Relaxed);
    refresh_route_six();
    sync_ps5_layers();
    clear_rings();
    wake_player();
}

#[cfg(all(windows, test))]
pub(super) fn player_started_for_test() -> bool {
    PLAYER_STARTED.load(Ordering::Acquire)
}

#[cfg(all(windows, test))]
pub(super) fn reset_for_test() {
    STOPPING.store(false, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    STREAMING.store(false, Ordering::Release);
    LIVE_DISABLED.store(false, Ordering::Release);
    RUMBLE_LEVELS.store(0, Ordering::Relaxed);
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookDisabledBy {
    Haptics,
    DualSense,
}

// Only Auto consults the HID setting. Explicit haptics can use USB audio
// independently of HID.
#[cfg(windows)]
fn hook_disabled_by(
    setting: HapticsSetting,
    mode: impl FnOnce() -> super::playstation::Mode,
) -> Option<HookDisabledBy> {
    match setting {
        HapticsSetting::Off => Some(HookDisabledBy::Haptics),
        HapticsSetting::Auto if mode() == super::playstation::Mode::Off => {
            Some(HookDisabledBy::DualSense)
        }
        HapticsSetting::Auto | HapticsSetting::ForceOn => None,
    }
}

/// Puts the hook in front of the mixer's output step and starts the player
/// when enabled (on by default when a PlayStation controller is detected or
/// connects later; `LARP_DS_HAPTICS=0` disables it).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
pub(super) unsafe fn apply_asked(base: usize, size: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let setting = parse_haptics_setting(std::env::var("LARP_DS_HAPTICS").ok().as_deref());
    match hook_disabled_by(setting, super::playstation::mode) {
        Some(HookDisabledBy::Haptics) => {
            #[cfg(feature = "diagnostics")]
            cadence::on_hook(Err(
                "LARP_DS_HAPTICS=0 disables the mixer hook. Restore Auto for haptics and DualSense, then restart.",
            ));
            tracing::debug!("haptics: disabled by LARP_DS_HAPTICS=0");
            return;
        }
        Some(HookDisabledBy::DualSense) => {
            #[cfg(feature = "diagnostics")]
            cadence::on_hook(Err(
                "LARP_DUALSENSE=0 disables the mixer hook with automatic haptics. Restore Auto for DualSense and restart.",
            ));
            tracing::debug!("haptics: skipped because LARP_DUALSENSE=0");
            return;
        }
        None => {}
    }
    LOG.store(
        super::playstation::env_flag("LARP_HAPTICS_LOG"),
        Ordering::Relaxed,
    );
    if OUTPUT_STEP + OUTPUT_PROLOGUE.len() > size {
        #[cfg(feature = "diagnostics")]
        cadence::on_hook(Err("mixer output step outside the main image"));
        return;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if found != OUTPUT_PROLOGUE {
        #[cfg(feature = "diagnostics")]
        cadence::on_hook(Err("unexpected mixer output step prologue"));
        tracing::warn!(
            "haptics: not hooked, the mixer's output step is not the expected code (another build?)"
        );
        return;
    }
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    // SAFETY: allocate RW first, populate the trampoline, then lock down to RX (W^X).
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        #[cfg(feature = "diagnostics")]
        cadence::on_hook(Err("mixer trampoline allocation failed"));
        return;
    }
    // SAFETY: our RW page: write the displaced prologue and jump back after it,
    // then transition to RX and flush the instruction cache.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), trampoline, OUTPUT_PROLOGUE.len());
        let back = jump(at + OUTPUT_PROLOGUE.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            trampoline.add(OUTPUT_PROLOGUE.len()),
            back.len(),
        );
        let mut old = 0;
        if VirtualProtect(trampoline.cast(), 64, PAGE_EXECUTE_READ, &mut old) == 0 {
            let _ = VirtualFree(trampoline.cast(), 0, MEM_RELEASE);
            #[cfg(feature = "diagnostics")]
            cadence::on_hook(Err("mixer trampoline not executable"));
            tracing::warn!("haptics: not hooked, trampoline page would not become RX");
            return;
        }
        let _ = FlushInstructionCache(GetCurrentProcess(), trampoline.cast(), 64);
    }
    GAIN.store(gain_from_env().to_bits(), Ordering::Relaxed);
    RUMBLE_MIX.store(rumble_mix_from_env().to_bits(), Ordering::Relaxed);
    let speaker = std::env::var("LARP_DS_SPEAKER").ok();
    SPEAKER.store(
        on_unless_off("LARP_DS_SPEAKER", speaker.as_deref()),
        Ordering::Relaxed,
    );
    SPK_GAIN.store(speaker_gain_from_env().to_bits(), Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);
    IMAGE.store(base, Ordering::Relaxed);
    let mut patch = [0x90u8; OUTPUT_PROLOGUE.len()];
    patch[..14].copy_from_slice(&jump(
        output_step as unsafe extern "system" fn(usize) -> usize as usize,
    ));
    let mut old = 0;
    // SAFETY: the title's function head (checked above), made writable for the write and put back.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            TRAMPOLINE.store(0, Ordering::Relaxed);
            let _ = VirtualFree(trampoline.cast(), 0, MEM_RELEASE);
            #[cfg(feature = "diagnostics")]
            cadence::on_hook(Err("mixer output step not writable"));
            tracing::warn!("haptics: not hooked, the mixer's code would not become writable");
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
        let _ = FlushInstructionCache(GetCurrentProcess(), at as *const _, patch.len());
    }
    // SAFETY: as above: the mapped image, before the title runs.
    if !unsafe { hook_pad_speaker(base, size) } {
        tracing::warn!(
            "haptics: the pad speaker is not hooked (another build?); its sounds stay on the TV"
        );
    } else if OUTPUT_LAYOUT + size_of::<u32>() <= size {
        OUTPUT_LAYOUT_AT.store(base + OUTPUT_LAYOUT, Ordering::Relaxed);
    }
    let ps5_layers = std::env::var("LARP_HAPTICS_PS5_LAYERS").ok();
    if !on_unless_off("LARP_HAPTICS_PS5_LAYERS", ps5_layers.as_deref()) {
        tracing::info!("haptics: PS5 haptics layers off (LARP_HAPTICS_PS5_LAYERS)");
    } else if PS5_LAYERS_GATE + PS5_LAYERS_GATE_BYTES.len() <= size
        // SAFETY: inside the mapped image (checked first).
        && unsafe {
            std::slice::from_raw_parts(
                (base + PS5_LAYERS_GATE) as *const u8,
                PS5_LAYERS_GATE_BYTES.len(),
            )
        } == PS5_LAYERS_GATE_BYTES
    {
        PS5_LAYERS_AT.store(base + PS5_LAYERS_GATE, Ordering::Release);
        tracing::info!(
            "haptics: PS5 haptics layers follow the DualSense haptics (global audio variable 0x78271aca = 1 while they play, as on PS5)"
        );
    } else {
        tracing::warn!("haptics: the PS5 haptics layers are not enabled (another build?)");
    }
    HOOKED.store(true, Ordering::Release);
    #[cfg(feature = "diagnostics")]
    cadence::on_hook(Ok(()));
    if setting == HapticsSetting::ForceOn || super::playstation::present() {
        start_player();
    } else {
        tracing::info!(
            "haptics: mixer hook ready in standby (will start automatically when a PlayStation pad connects; LARP_DS_HAPTICS=0 disables)"
        );
    }
}

/// A page of ours within a rel32 reach of the image (below it), for code the
/// image jumps to with 32-bit displacements.
///
/// # Safety
/// `base` is the mapped image's base.
#[cfg(windows)]
unsafe fn alloc_near(base: usize) -> *mut u8 {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };
    const GRANULE: usize = 0x1_0000;
    const REACH: usize = 0x6000_0000;
    let mut at = (base & !(GRANULE - 1)).saturating_sub(GRANULE);
    let lowest = base.saturating_sub(REACH).max(GRANULE);
    while at >= lowest {
        // SAFETY: asks for a fresh page at a free address; fails when taken.
        let page = unsafe {
            VirtualAlloc(
                at as *const _,
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if !page.is_null() {
            return page.cast();
        }
        at -= GRANULE;
    }
    std::ptr::null_mut()
}

/// Gives back a page from [`alloc_near`] that nothing uses.
///
/// # Safety
/// `page` is such a page and nothing points at it.
#[cfg(windows)]
unsafe fn free_page(page: *mut u8) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    // SAFETY: per the contract.
    unsafe { VirtualFree(page.cast(), 0, MEM_RELEASE) };
}

/// Writes `bytes` over the image's (code or read-only data) at `at`.
///
/// # Safety
/// `at..at + bytes.len()` is inside the mapped image and nothing runs it yet.
#[cfg(windows)]
unsafe fn write_image(at: usize, bytes: &[u8]) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    let mut old = 0;
    // SAFETY: per the contract; protection put back after the write.
    unsafe {
        if VirtualProtect(
            at as *const _,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as *const _, bytes.len(), old, &mut old);
    }
    true
}

/// Patches the PS5 layers' gate while the DualSense's haptics play, and
/// puts the title's bytes back when they stop (see [`PS5_LAYERS_GATE`]).
/// Writes only on a change; a 2-byte write the title reads as either form.
pub(super) fn sync_ps5_layers() {
    let at = PS5_LAYERS_AT.load(Ordering::Acquire);
    if at == 0 {
        return;
    }
    let want = ACTIVE.load(Ordering::Acquire)
        && PLAYING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire);
    if PS5_LAYERS_PATCHED.load(Ordering::Acquire) == want {
        return;
    }
    let mut on = super::lock(&PS5_LAYERS_ON);
    if *on == want {
        return;
    }
    let bytes = if want {
        &PS5_LAYERS_GATE_PATCH
    } else {
        &PS5_LAYERS_GATE_BYTES
    };
    // SAFETY: the gate checked at install, in the mapped image.
    if unsafe { write_image(at, bytes) } {
        *on = want;
        PS5_LAYERS_PATCHED.store(want, Ordering::Release);
        tracing::info!(
            on = want,
            "haptics: PS5 haptics layers {}",
            if want {
                "on (DualSense haptics playing)"
            } else {
                "off (no DualSense haptics)"
            }
        );
    }
}

/// Sends route 6 to the `Pad` group (see the module header): points
/// `PadHaptics`'s tail call at [`after_pad_haptics`] and route 6's jump table
/// entry at [`speaker_route`], through jumps in a page near the image. Every
/// site is checked first; nothing is written unless all match.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
unsafe fn hook_pad_speaker(base: usize, size: usize) -> bool {
    let entry = |route: usize| ROUTE_TABLE + (route - ROUTE_FIRST) * 4;
    let in_image = |at: usize, len: usize| at + len <= size;
    if !in_image(PAD_HAPTICS_TAIL, 5)
        || !in_image(ROUTE_REWRITE, ROUTE_REWRITE_BYTES.len())
        || !in_image(ROUTE6_BRANCH, ROUTE6_BRANCH_BYTES.len())
        || !in_image(RADIO_GROUP_STORE, RADIO_GROUP_STORE_BYTES.len())
        || !in_image(RADIO_UPDATE, RADIO_UPDATE_PROLOGUE.len())
        || !in_image(SOUND_OF_HANDLE, SOUND_OF_HANDLE_PROLOGUE.len())
        || !in_image(SOUND_STOP, SOUND_STOP_PROLOGUE.len())
        || !in_image(REGISTER_GROUP, REGISTER_GROUP_PROLOGUE.len())
        || !in_image(CREATE_GROUP, CREATE_GROUP_PROLOGUE.len())
        || !in_image(entry(ROUTE_HAPTICS), 4)
    {
        return false;
    }
    // SAFETY: inside the mapped image (checked above).
    let bytes = |at: usize, len: usize| unsafe {
        std::slice::from_raw_parts((base + at) as *const u8, len)
    };
    // SAFETY: as above.
    let table =
        |route: usize| unsafe { std::ptr::read_unaligned((base + entry(route)) as *const i32) };
    let points_at = |route: usize, target: usize| {
        (ROUTE_TABLE as i64 + i64::from(table(route))) == target as i64
    };
    if bytes(PAD_HAPTICS_TAIL, 5) != PAD_HAPTICS_TAIL_BYTES
        || bytes(ROUTE_REWRITE, ROUTE_REWRITE_BYTES.len()) != ROUTE_REWRITE_BYTES
        || bytes(ROUTE6_BRANCH, ROUTE6_BRANCH_BYTES.len()) != ROUTE6_BRANCH_BYTES
        || bytes(RADIO_GROUP_STORE, RADIO_GROUP_STORE_BYTES.len()) != RADIO_GROUP_STORE_BYTES
        || bytes(RADIO_UPDATE, RADIO_UPDATE_PROLOGUE.len()) != RADIO_UPDATE_PROLOGUE
        || bytes(SOUND_OF_HANDLE, SOUND_OF_HANDLE_PROLOGUE.len()) != SOUND_OF_HANDLE_PROLOGUE
        || bytes(SOUND_STOP, SOUND_STOP_PROLOGUE.len()) != SOUND_STOP_PROLOGUE
        || bytes(REGISTER_GROUP, REGISTER_GROUP_PROLOGUE.len()) != REGISTER_GROUP_PROLOGUE
        || bytes(CREATE_GROUP, CREATE_GROUP_PROLOGUE.len()) != CREATE_GROUP_PROLOGUE
        || !points_at(ROUTE_SPEAKER, ROUTE_NONE_TARGET)
        || !points_at(ROUTE_HAPTICS, ROUTE_HAPTICS_TARGET)
    {
        return false;
    }
    // SAFETY: the image's base.
    let page = unsafe { alloc_near(base) };
    if page.is_null() {
        return false;
    }
    let page = page as usize;
    // Nothing points at the page until the image is written: give it back
    // when a jump can't reach.
    let give_up = || {
        // SAFETY: our page from `alloc_near`, unused.
        unsafe { free_page(page as *mut u8) };
        false
    };
    // Two absolute jumps (`jmp [rip+0]; dq target`), 16 bytes apart; then
    // the rewrite's stub (`mov edi, [rip+disp]; jmp [rip+0]; dq next`) and
    // the u32 it loads; then the radio stub's u32 and the stub.
    let tail_stub = page;
    let route_stub = page + 16;
    let rewrite_stub = page + 32;
    let slot = page + 64;
    let radio_flag = page + 72;
    let radio_at = page + 96;
    // Then the update's trampoline (its prologue, then a jump back) and the
    // jump to ours.
    let update_trampoline = page + 160;
    let update_stub = page + 208;
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    let rel = |from: usize, to: usize| i32::try_from(to as i64 - from as i64).ok();
    let (Some(tail_rel), Some(route_rel), Some(rewrite_rel), Some(slot_rel)) = (
        rel(base + PAD_HAPTICS_TAIL + 5, tail_stub),
        rel(base + ROUTE_TABLE, route_stub),
        rel(base + ROUTE_REWRITE + 5, rewrite_stub),
        rel(rewrite_stub + 6, slot),
    ) else {
        return give_up();
    };
    let Some(update_rel) = rel(base + RADIO_UPDATE + 5, update_stub) else {
        return give_up();
    };
    let (Some(radio), Some(radio_rel)) = (
        radio_stub(radio_at, radio_flag, base + RADIO_GROUP_STORE_NEXT),
        rel(base + RADIO_GROUP_STORE + 5, radio_at),
    ) else {
        return give_up();
    };
    // SAFETY: our page, sized for both jumps.
    unsafe {
        let after =
            jump(after_pad_haptics as unsafe extern "system" fn(usize, usize) -> usize as usize);
        std::ptr::copy_nonoverlapping(after.as_ptr(), tail_stub as *mut u8, after.len());
        let route = jump(speaker_route as extern "system" fn(usize, u32, u32) -> i32 as usize);
        std::ptr::copy_nonoverlapping(route.as_ptr(), route_stub as *mut u8, route.len());
        let mut load = [0x8b, 0x3d, 0, 0, 0, 0];
        load[2..].copy_from_slice(&slot_rel.to_le_bytes());
        std::ptr::copy_nonoverlapping(load.as_ptr(), rewrite_stub as *mut u8, load.len());
        let on = jump(base + ROUTE_REWRITE_NEXT);
        std::ptr::copy_nonoverlapping(on.as_ptr(), (rewrite_stub + 6) as *mut u8, on.len());
        (*(slot as *const AtomicU32)).store(2, Ordering::Relaxed);
        std::ptr::copy_nonoverlapping(radio.as_ptr(), radio_at as *mut u8, radio.len());
        (*(radio_flag as *const AtomicU32)).store(0, Ordering::Relaxed);
        let prologue = RADIO_UPDATE_PROLOGUE;
        std::ptr::copy_nonoverlapping(
            prologue.as_ptr(),
            update_trampoline as *mut u8,
            prologue.len(),
        );
        let back = jump(base + RADIO_UPDATE + prologue.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            (update_trampoline + prologue.len()) as *mut u8,
            back.len(),
        );
        let ours =
            jump(radio_update as extern "system" fn(usize, usize, usize, usize) -> usize as usize);
        std::ptr::copy_nonoverlapping(ours.as_ptr(), update_stub as *mut u8, ours.len());
    }
    ROUTE_SLOT.store(slot, Ordering::Release);
    RADIO_SLOT.store(radio_flag, Ordering::Release);
    RADIO_ORIGINAL.store(update_trampoline, Ordering::Release);
    RADIO_BASE.store(base, Ordering::Release);
    let mut update_jump = [0xe9, 0, 0, 0, 0];
    update_jump[1..].copy_from_slice(&update_rel.to_le_bytes());
    RADIO.store(
        parse_radio(&std::env::var("LARP_DS_POLICE_RADIO").unwrap_or_default()),
        Ordering::Relaxed,
    );
    // `jmp stub` and a 4-byte `nop` over the 9-byte store.
    let mut radio_jump = [0xe9, 0, 0, 0, 0, 0x0f, 0x1f, 0x40, 0x00];
    radio_jump[1..5].copy_from_slice(&radio_rel.to_le_bytes());
    let mut tail = [0xe9, 0, 0, 0, 0];
    tail[1..].copy_from_slice(&tail_rel.to_le_bytes());
    // SAFETY: sites checked above, in the mapped image, before the title runs.
    let mut rewrite = [0xe9, 0, 0, 0, 0];
    rewrite[1..].copy_from_slice(&rewrite_rel.to_le_bytes());
    // SAFETY: as above.
    unsafe {
        write_image(base + PAD_HAPTICS_TAIL, &tail)
            && write_image(base + entry(ROUTE_SPEAKER), &route_rel.to_le_bytes())
            && write_image(base + ROUTE6_BRANCH, &NOP6)
            && write_image(base + ROUTE_REWRITE, &rewrite)
            && write_image(base + RADIO_GROUP_STORE, &radio_jump)
            && write_image(base + RADIO_UPDATE, &update_jump)
    }
}

/// Plays the ring on the controller's audio endpoint.
#[cfg(windows)]
mod player {
    use super::super::Feedback;
    use super::{
        BACKLOG, BT_SINKS, FRAME, GAIN, LIVE_DISABLED, LOG, PLAYING, RATE, ROUTED, RUMBLE_MIX,
        Resampler, RumbleSynth, SPEAKER, SPK_GAIN, STOPPING, STREAMING, USB_PLAYING,
        current_rumble, interleave, lock, lock_speaker,
    };
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{E_POINTER, PROPERTYKEY};
    use windows::Win32::Media::Audio::{
        AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    /// `PKEY_Device_FriendlyName`.
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    /// Buffer asked of WASAPI (100 ns units).
    const BUFFER_HNS: i64 = 400_000;
    /// `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM on this thread of ours.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: no COM; not played");
            return;
        }
        let mut announced = false;
        while !STOPPING.load(Ordering::Acquire) {
            let before_probe = super::wake_seq();
            // SAFETY: COM calls with parameters built here.
            match unsafe { find() } {
                Ok(Some((opened, name))) => {
                    announced = false;
                    // SAFETY: as above.
                    if let Err(e) = unsafe { stream(&opened, &name) } {
                        if !STOPPING.load(Ordering::Acquire) {
                            tracing::warn!(error = %e, "haptics: playback stopped; looking for the controller again");
                        }
                    }
                }
                Ok(None) if !announced => {
                    tracing::warn!(
                        "haptics: no 4-channel DualSense audio endpoint that starts (connect it by USB); looking again every few seconds"
                    );
                    announced = true;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "haptics: could not list audio endpoints"),
            }
            // A Bluetooth pad may be taking the haptics ring meanwhile; the
            // speaker's ring is for this endpoint only.
            if BT_SINKS.load(Ordering::Acquire) == 0
                && let Some(ring) = lock().as_mut()
            {
                ring.clear();
            }
            if let Some(ring) = lock_speaker().as_mut() {
                ring.clear();
            }
            if STOPPING.load(Ordering::Acquire) {
                break;
            }
            super::wait_for_retry(before_probe, Duration::from_secs(3));
        }
    }

    /// Whether an endpoint name is the controller's.
    pub(super) fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    /// Starts the first DualSense candidate whose probed channel count is 4
    /// and whose start succeeds. Non-DualSense endpoints are passed over, and
    /// so is any candidate whose probe fails or reports another channel count,
    /// or whose start fails (e.g. a stale or asleep Bluetooth "Wireless
    /// Controller" endpoint that still reports a 4-channel format): the next
    /// 4-channel candidate is tried in the same pass, so a failing first one
    /// cannot hide a working one behind it.
    pub(super) fn select_endpoint<D, S, E, I, P, T>(
        candidates: I,
        mut probe_channels: P,
        mut start: T,
    ) -> Option<(S, String)>
    where
        I: IntoIterator<Item = (D, String)>,
        P: FnMut(&D, &str) -> Result<u16, E>,
        T: FnMut(&D, &str) -> Result<S, E>,
        E: std::fmt::Display,
    {
        for (device, name) in candidates {
            if !is_dualsense(&name) {
                continue;
            }
            match probe_channels(&device, &name) {
                Ok(4) => match start(&device, &name) {
                    Ok(started) => return Some((started, name)),
                    Err(error) => {
                        tracing::debug!(name, %error, "haptics: skipping controller endpoint that did not start");
                    }
                },
                Ok(channels) => {
                    tracing::debug!(
                        name,
                        channels,
                        "haptics: skipping non-4-channel controller endpoint"
                    );
                }
                Err(error) => {
                    tracing::debug!(name, %error, "haptics: skipping unavailable controller endpoint");
                }
            }
        }
        None
    }

    /// The controller's endpoint, started: a render endpoint by its name, with
    /// 4 channels, the first of them whose stream starts.
    unsafe fn find() -> windows::core::Result<Option<(Opened, String)>> {
        // SAFETY: COM calls with parameters built here; the property and the
        // mix format are read, then freed.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = list.GetCount()?;
            let mut candidates = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(device) = list.Item(i) else {
                    continue;
                };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                    continue;
                };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else {
                    continue;
                };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                candidates.push((device, name));
            }
            Ok(select_endpoint(
                candidates,
                |device, _| {
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                    let format = client.GetMixFormat()?;
                    if format.is_null() {
                        return Ok(0);
                    }
                    let channels = (*format).nChannels;
                    CoTaskMemFree(Some(format as *const _));
                    Ok::<u16, windows::core::Error>(channels)
                },
                |device, name| open(device, name),
            ))
        }
    }

    /// A controller endpoint whose shared-mode stream has started.
    struct Opened {
        client: IAudioClient,
        render: IAudioRenderClient,
        size: u32,
        channels: usize,
        float: bool,
        rate: u32,
        bits: u16,
    }

    /// Initializes and starts the endpoint's stream in its mix format; an error
    /// if any step fails or the format is one this player does not write.
    unsafe fn open(device: &IMMDevice, name: &str) -> windows::core::Result<Opened> {
        // SAFETY: COM calls with parameters built here; the mix format is read,
        // then freed.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            if format.is_null() {
                tracing::warn!(name, "haptics: controller returned null mix format");
                return Err(E_POINTER.into());
            }
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    // WAVEFORMATEXTENSIBLE: SubFormat after the 18-byte header and 6 more bytes.
                    let sub = (format as *const u8)
                        .add(24)
                        .cast::<GUID>()
                        .read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let result =
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            result?;
            if !(float && bits == 32 || !float && bits == 16) {
                tracing::warn!(
                    name,
                    bits,
                    float,
                    "haptics: the controller's mix format is not 32-bit float or 16-bit; not played"
                );
                return Err(AUDCLNT_E_UNSUPPORTED_FORMAT.into());
            }
            if rate != RATE {
                tracing::info!(
                    rate,
                    "haptics: controller mix rate differs from 48 kHz; enabling linear resampler"
                );
            }
            let size = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            Ok(Opened {
                client,
                render,
                size,
                channels,
                float,
                rate,
                bits,
            })
        }
    }

    unsafe fn stream(opened: &Opened, name: &str) -> windows::core::Result<()> {
        let &Opened {
            ref client,
            ref render,
            size,
            channels,
            float,
            rate,
            bits,
        } = opened;
        // SAFETY: COM calls on the started stream; the render buffer is
        // written only between `GetBuffer` and `ReleaseBuffer`.
        unsafe {
            // While this endpoint plays: Bluetooth pads leave the ring to it
            // (`USB_PLAYING`, #3351), the HID reader keeps the rumble bits of
            // its reports clear (`STREAMING`, #1909), and route 6 goes to the
            // `Pad` group (`PLAYING`, #3116). One guard clears all three
            // however playback ends, and route 6 goes back to the TV.
            struct Playing;
            impl Drop for Playing {
                fn drop(&mut self) {
                    USB_PLAYING.store(false, Ordering::Release);
                    STREAMING.store(false, Ordering::Release);
                    PLAYING.store(false, Ordering::Release);
                    super::refresh_route_six();
                    super::sync_ps5_layers();
                }
            }
            USB_PLAYING.store(true, Ordering::Release);
            STREAMING.store(true, Ordering::Release);
            PLAYING.store(true, Ordering::Release);
            super::refresh_route_six();
            let _playing = Playing;
            tracing::info!(
                name,
                channels,
                rate,
                bits,
                buffer = size,
                rumble_mix =
                    format_args!("{:.2}", f32::from_bits(RUMBLE_MIX.load(Ordering::Relaxed))),
                speaker = SPEAKER.load(Ordering::Relaxed),
                "haptics: playing on the controller: PadHaptics + fused rumble on channels 3 and 4, the Pad group (speaker) on 1 and 2"
            );
            let target = ((u64::from(rate) * 25 / 1000) as u32)
                .max(FRAME as u32)
                .min(size);
            let in_cap = ((size as f64 * f64::from(RATE) / f64::from(rate.max(1))).ceil() as usize
                + 4)
            .max(size as usize);
            // At 48 kHz: the haptics (then the synth's output) and the
            // speaker's frames, each ring's padded with silence up to the
            // other's length.
            let mut frames = vec![[0f32; 2]; in_cap];
            let mut spoken = vec![[0f32; 2]; in_cap];
            // At the endpoint's rate, when it is not 48 kHz.
            let mut resampled = vec![[0f32; 2]; size as usize];
            let mut resampled_speaker = vec![[0f32; 2]; size as usize];
            let mut mixed = vec![0f32; size as usize * channels];
            let mut synth = RumbleSynth::new();
            let mut applied = Feedback::current();
            // One resampler per stream; fed the same lengths, they give the
            // same frame counts.
            let mut resampler = Resampler::new(rate);
            let mut speaker_resampler = Resampler::new(rate);
            let mut logged = Instant::now();
            let (mut played, mut starved) = (0u64, 0u64);
            // Event edges for LARP_HAPTICS_LOG: the submix split into events,
            // so the log says which in-game moments drive the pad speaker.
            let level_db = std::env::var("LARP_HAPTICS_LEVEL_DB")
                .ok()
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(-60.0);
            let level_thresh = 10f32.powf(level_db / 20.0);
            let mut edge_logged = Instant::now();
            let mut win_peak = 0f32;
            let mut event = false;
            let mut event_since = Instant::now();
            let mut quiet = 0u32;
            while !STOPPING.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(3));
                // Live toggles (F10) change who gets route 6, and whether
                // the PS5's haptics layers play.
                super::refresh_route_six();
                super::sync_ps5_layers();
                if STOPPING.load(Ordering::Acquire) {
                    break;
                }
                // At a new strength setting the rumble starts over. At 0 the
                // ring gets no haptics and the rumble is still; the stream
                // plays on, since it carries the pad's speaker too. What
                // WASAPI already has (`target`, 25 ms at most) still plays.
                let now = Feedback::current();
                if now != applied {
                    synth = RumbleSynth::new();
                    applied = now;
                }
                if LIVE_DISABLED.load(Ordering::Acquire) {
                    synth = RumbleSynth::new();
                    continue;
                }
                let padding = client.GetCurrentPadding()?;
                if padding >= target {
                    continue;
                }
                let want = (target - padding) as usize;
                let in_want = if rate == RATE {
                    want.min(frames.len())
                } else {
                    ((want as f64 * f64::from(RATE) / f64::from(rate.max(1))).floor() as usize)
                        .max(1)
                        .min(frames.len())
                };
                let reset =
                    LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5);
                // Each ring on its own: a group the title skips (nothing to
                // play) leaves its ring empty, and its channels play silence.
                let take = |ring: &mut Option<super::Ring>, out: &mut [[f32; 2]]| {
                    let ring = ring.as_mut()?;
                    ring.trim(BACKLOG);
                    let got = ring.pop_into(out);
                    let stats = (ring.frames, ring.dropped, ring.peak);
                    if reset {
                        ring.frames = 0;
                        ring.dropped = 0;
                        ring.peak = 0.0;
                    }
                    Some((got, stats))
                };
                let Some((got_haptics, stats)) = take(&mut lock(), &mut frames[..in_want]) else {
                    return Ok(());
                };
                let (got_speaker, speaker_stats) =
                    take(&mut lock_speaker(), &mut spoken[..in_want]).unwrap_or((0, (0, 0, 0.0)));
                // Muted since the frames went into the ring.
                if !applied.allows() {
                    frames[..got_haptics].fill([0.0; 2]);
                }
                let (target_low, target_high) = current_rumble();
                let mix = f32::from_bits(RUMBLE_MIX.load(Ordering::Relaxed));
                let mut got = got_haptics.max(got_speaker);
                // When PadHaptics is quiet but SetRumbleState is active (or decaying),
                // synthesize a short chunk so rumble stays responsive without adding latency.
                if got == 0 && synth.is_active(target_low, target_high, mix) {
                    got = in_want.min(FRAME);
                }
                frames[got_haptics..got].fill([0.0; 2]);
                spoken[got_speaker..got].fill([0.0; 2]);
                if LOG.load(Ordering::Relaxed) {
                    if got_speaker > 0 {
                        let mut peak = 0f32;
                        for &[l, r] in &spoken[..got_speaker] {
                            peak = peak.max(l.abs()).max(r.abs());
                        }
                        win_peak = win_peak.max(peak);
                    }
                    if edge_logged.elapsed() >= Duration::from_millis(500) {
                        let secs = edge_logged.elapsed().as_secs_f32();
                        let peak = std::mem::replace(&mut win_peak, 0f32);
                        edge_logged = Instant::now();
                        if peak >= level_thresh {
                            let peak_db = 20.0 * peak.log10();
                            if !event {
                                event = true;
                                event_since = Instant::now();
                                tracing::info!(peak_db, "haptics: pad speaker sound started");
                            }
                            quiet = 0;
                            tracing::info!(peak_db, window_s = secs, "haptics: pad speaker level");
                        } else if event {
                            quiet += 1;
                            if quiet >= 2 {
                                tracing::info!(
                                    duration_s = event_since.elapsed().as_secs_f32(),
                                    "haptics: pad speaker sound ended"
                                );
                                event = false;
                                quiet = 0;
                            }
                        }
                    }
                }
                // Nothing to play: let the endpoint run dry (it plays silence)
                // rather than add latency ahead of the next haptic sound.
                if got > 0 {
                    let gain = f32::from_bits(GAIN.load(Ordering::Relaxed));
                    let speaker_gain = if SPEAKER.load(Ordering::Relaxed) {
                        f32::from_bits(SPK_GAIN.load(Ordering::Relaxed))
                    } else {
                        0.0
                    };
                    // #1909's synth and limiter run on the haptics frames
                    // only (their gain applied there); the speaker keeps its
                    // own gain and clamp (#3116).
                    for frame in &mut frames[..got] {
                        *frame = synth.process_frame(*frame, gain, target_low, target_high, mix);
                    }
                    let (ready, ready_speaker): (&[[f32; 2]], &[[f32; 2]]) = if rate == RATE {
                        (&frames[..got], &spoken[..got])
                    } else {
                        let n = resampler.process(&frames[..got], &mut resampled[..want]);
                        let m = speaker_resampler
                            .process(&spoken[..got], &mut resampled_speaker[..want]);
                        let n = n.min(m);
                        (&resampled[..n], &resampled_speaker[..n])
                    };
                    if !ready.is_empty() {
                        let out_frames = ready.len();
                        let data = render.GetBuffer(out_frames as u32)?;
                        let out = &mut mixed[..out_frames * channels];
                        // The haptics are at their gain and limited already.
                        interleave(ready, ready_speaker, 1.0, speaker_gain, channels, out);
                        if float {
                            std::ptr::copy_nonoverlapping(
                                out.as_ptr(),
                                data.cast::<f32>(),
                                out.len(),
                            );
                        } else {
                            let data =
                                std::slice::from_raw_parts_mut(data.cast::<i16>(), out.len());
                            for (d, &s) in data.iter_mut().zip(out.iter()) {
                                *d = (s * 32767.0) as i16;
                            }
                        }
                        render.ReleaseBuffer(out_frames as u32, 0)?;
                        played += out_frames as u64;
                    }
                } else if padding == 0 {
                    starved += 1;
                }
                if LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5) {
                    let secs = logged.elapsed().as_secs_f32();
                    tracing::info!(
                        mixer_frames_per_s = stats.0 as f32 / secs,
                        dropped = stats.1,
                        peak_db = 20.0 * stats.2.max(1e-9).log10(),
                        gain_db = 20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10(),
                        peak_after_gain_db = 20.0 * stats.2.max(1e-9).log10()
                            + 20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10(),
                        speaker_frames_per_s = speaker_stats.0 as f32 / secs,
                        speaker_peak_db = 20.0 * speaker_stats.2.max(1e-9).log10(),
                        route6_lookups = ROUTED.swap(0, Ordering::Relaxed),
                        output_layout = super::output_layout(),
                        rumble_heavy = format_args!("{target_low:.2}"),
                        rumble_light = format_args!("{target_high:.2}"),
                        played_per_s = played as f32 / secs,
                        starved,
                        "haptics: levels"
                    );
                    logged = Instant::now();
                    played = 0;
                    starved = 0;
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }
}

/// Hooks the mixer when `LARP_DS_HAPTICS` is on (default on when a PlayStation
/// controller is detected; `0` disables), once, in the main image.
#[cfg(windows)]
pub(super) fn install() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(base) = crate::runtime::main_image() else {
        #[cfg(feature = "diagnostics")]
        cadence::on_hook(Err("main image unavailable"));
        return;
    };
    // SAFETY: called while the HLE modules are set up, before the title runs.
    unsafe { apply_asked(base, crate::runtime::image_size(base)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The route tests set the same globals: one at a time.
    static ROUTE_STATE: Mutex<()> = Mutex::new(());

    #[test]
    fn title_slider_mutes_all_feedback_and_discards_pending_data() {
        use super::super::{Feedback, playstation};

        // Isolate title settings, the audio ring and the live trigger gate
        // from the other tests. This fixture opens no hardware devices.
        const CHILD: &str = "LARP_TEST_CONTROLLER_FEEDBACK";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env(CHILD, "1")
                .env("LARP_DS_TRIGGERS", "1")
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

        let apply = |strength: u32| {
            let mut block = [0u8; larp_game::settings::BLOCK_SIZE];
            block[0x230..0x234].copy_from_slice(&strength.to_le_bytes());
            // SAFETY: complete private settings block, no title initialized.
            unsafe { crate::settings::applying(block.as_mut_ptr()) };
        };
        apply(10);
        let original = Feedback::current();
        let motors = original.motors(10, 20);
        assert_eq!(motors.speeds(), (10, 20));
        let mut ring = Ring::new(8);
        ring.push(&[1.0], &[1.0]);
        *lock() = Some(ring);
        // The pad's speaker is sound, not feedback: its ring stays.
        let mut spoken = Ring::new(8);
        spoken.push(&[1.0], &[1.0]);
        *lock_speaker() = Some(spoken);
        set_rumble(motors);
        assert_ne!(current_rumble(), (0.0, 0.0));
        playstation::set_live_trigger_intensity("strong");
        playstation::set_levels(original, 1.0, 1.0);
        let active = playstation::triggers();
        assert_ne!(active, playstation::Triggers::default());

        apply(0);
        assert_eq!(motors.speeds(), (0, 0));
        assert_eq!(lock().as_ref().unwrap().len, 0);
        assert_eq!(lock_speaker().as_ref().unwrap().len, 1);
        assert_eq!(current_rumble(), (0.0, 0.0));
        assert_eq!(playstation::triggers(), playstation::Triggers::default());
        playstation::set_levels(Feedback::current(), 1.0, 1.0);
        apply(1);
        // A late event from before the mute must also stay silent.
        playstation::set_levels(original, 1.0, 1.0);
        assert_eq!(playstation::triggers(), playstation::Triggers::default());
        assert_eq!(motors.speeds(), (0, 0));
        assert_eq!(current_rumble(), (0.0, 0.0), "a level from before the mute came back");
        let resumed = Feedback::current();
        assert_eq!(resumed.motors(10, 20).speeds(), (10, 20));
        playstation::set_levels(resumed, 1.0, 1.0);
        assert_eq!(playstation::triggers(), active);
    }

    #[test]
    fn ring_keeps_order_and_drops_oldest() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        r.push(&[4.0, 5.0], &[-4.0, -5.0]);
        assert_eq!(r.dropped, 1);
        assert_eq!(r.frames, 2);
        assert_eq!(r.peak, 5.0);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(
            out[..4],
            [[2.0, -2.0], [3.0, -3.0], [4.0, -4.0], [5.0, -5.0]]
        );
        assert_eq!(r.pop_into(&mut out), 0);
        r.push(&[1.0, 2.0, 3.0], &[0.0; 3]);
        r.trim(1);
        assert_eq!(r.pop_into(&mut out), 1);
        assert_eq!(out[0], [3.0, 0.0]);
    }

    #[test]
    fn interleaves_on_channels_3_and_4() {
        let mut out = [9.0f32; 8];
        interleave(&[[0.1, -0.2], [0.5, 0.9]], &[], 2.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.2, -0.4, 0.0, 0.0, 1.0, 1.0]);
        // Fewer than 4 channels: nothing is played.
        let mut out = [9.0f32; 4];
        interleave(
            &[[0.1, 0.2], [0.3, 0.4]],
            &[[0.1, 0.2]],
            1.0,
            1.0,
            2,
            &mut out,
        );
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn soft_limiter_is_linear_inside_knee_and_monotonic_above() {
        assert_eq!(soft_limit(0.0), 0.0);
        assert_eq!(soft_limit(0.75), 0.75);
        assert_eq!(soft_limit(-0.75), -0.75);
        assert_eq!(soft_limit(f32::NAN), 0.0);
        assert_eq!(soft_limit(f32::INFINITY), 0.0);
        let a = soft_limit(0.9);
        let b = soft_limit(1.25);
        let c = soft_limit(1.75);
        let d = soft_limit(4.0);
        assert!(a > 0.75 && a < b && b < c && c < 1.0);
        assert!(d >= c && d <= 1.0);
        assert!((soft_limit(-1.25) + b).abs() < 1e-6);
    }

    #[test]
    fn rumble_synth_fuses_levels_ducks_for_pad_haptics_and_decays_to_idle() {
        let mut synth = RumbleSynth::new();
        assert!(!synth.is_active(0.0, 0.0, DEFAULT_RUMBLE_MIX));
        assert!(synth.is_active(0.6, 0.0, DEFAULT_RUMBLE_MIX));
        assert!(!synth.is_active(0.6, 0.0, 0.0));
        // Plain PadHaptics (rumble idle or mix == 0) preserves stock [-1, 1] clamping.
        assert_eq!(synth.process_frame([0.9, -1.2], 1.0, 0.0, 0.0, DEFAULT_RUMBLE_MIX), [0.9, -1.0]);
        assert_eq!(synth.process_frame([0.9, -1.2], 1.0, 1.0, 1.0, 0.0), [0.9, -1.0]);

        // Sustained low-only rumble should produce left-weighted energy.
        let mut energy_l = 0.0f32;
        let mut energy_r = 0.0f32;
        for _ in 0..2400 {
            let [l, r] = synth.process_frame([0.0, 0.0], 1.0, 0.8, 0.0, 0.65);
            assert!(l.abs() <= 1.0 && r.abs() <= 1.0);
            energy_l += l * l;
            energy_r += r * r;
        }
        assert!(energy_l > energy_r && energy_r > 1.0);

        // Strong PadHaptics engages sidechain ducking on the synthesized rumble.
        let mut quiet_pad = RumbleSynth::new();
        let mut loud_pad = RumbleSynth::new();
        for _ in 0..1000 {
            quiet_pad.process_frame([0.0, 0.0], 1.0, 1.0, 1.0, 0.65);
            loud_pad.process_frame([0.5, 0.5], 1.0, 1.0, 1.0, 0.65);
        }
        let mut q_peak = 0.0f32;
        let mut l_peak = 0.0f32;
        for _ in 0..480 {
            let [ql, qr] = quiet_pad.process_frame([0.0, 0.0], 1.0, 1.0, 1.0, 0.65);
            let [ll, lr] = loud_pad.process_frame([0.0, 0.0], 1.0, 1.0, 1.0, 0.65);
            q_peak = q_peak.max(ql.abs()).max(qr.abs());
            l_peak = l_peak.max(ll.abs()).max(lr.abs());
        }
        assert!(
            l_peak < q_peak * 0.75,
            "expected ducking: loud={l_peak}, quiet={q_peak}"
        );

        // Zeroing target levels decays cleanly back to idle.
        for _ in 0..12_000 {
            synth.process_frame([0.0, 0.0], 1.0, 0.0, 0.0, 0.65);
        }
        assert!(!synth.is_active(0.0, 0.0, 0.65));
    }

    #[test]
    fn resampler_preserves_rate_ratios_and_clamps_short_output() {
        let input: Vec<[f32; 2]> = (0..480)
            .map(|i| {
                let s = (TAU * 100.0 * i as f32 / RATE as f32).sin();
                [s, -s]
            })
            .collect();
        let mut down = Resampler::new(44_100);
        let mut out_44 = vec![[0.0; 2]; 512];
        let n44 = down.process(&input, &mut out_44);
        // 480 frames @ 48 kHz ~= 441 frames @ 44.1 kHz.
        assert!((439..=442).contains(&n44), "got {n44} frames for 44.1 kHz");

        let mut up = Resampler::new(96_000);
        let mut out_96 = vec![[0.0; 2]; 1024];
        let n96 = up.process(&input, &mut out_96);
        assert!((956..=960).contains(&n96), "got {n96} frames for 96 kHz");

        // Even if an output slice is shorter than expected, pos stays bounded >= -1.0.
        let mut short = Resampler::new(44_100);
        let mut tiny = vec![[0.0; 2]; 100];
        assert_eq!(short.process(&input, &mut tiny), 100);
        assert!(short.pos >= -1.0);
    }

    #[test]
    fn rumble_follows_the_motors_request() {
        use super::super::{Feedback, Motors};
        set_rumble(Feedback::current().motors(0x8000, u16::MAX));
        let (low, high) = current_rumble();
        assert!((low - 0.5).abs() < 1e-3 && (high - 1.0).abs() < 1e-4);

        // The pad is no longer the one the title's rumble goes to.
        set_rumble(Motors::default());
        assert_eq!(current_rumble(), (0.0, 0.0));
    }

    #[test]
    fn speaker_plays_its_own_group_on_channels_1_and_2() {
        // The speaker's frames, not the haptics', go to channels 1 and 2.
        let mut out = [9.0f32; 8];
        interleave(
            &[[0.1, -0.2], [0.5, 0.9]],
            &[[0.25, 0.25]],
            1.0,
            2.0,
            4,
            &mut out,
        );
        assert_eq!(out, [0.5, 0.5, 0.1, -0.2, 0.0, 0.0, 0.5, 0.9]);
        // Speaker only: the actuators stay still.
        let mut out = [9.0f32; 8];
        interleave(&[], &[[0.3, 0.3], [-0.6, -0.6]], 8.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.3, 0.3, 0.0, 0.0, -0.6, -0.6, 0.0, 0.0]);
        // A zero speaker gain keeps the speaker silent.
        let mut out = [9.0f32; 4];
        interleave(&[], &[[0.3, 0.3]], 1.0, 0.0, 4, &mut out);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn the_pad_group_s_centre_is_folded_as_for_stereo_output() {
        // Surround output: the sound is on the centre alone.
        let silence = [0.0f32; FRAME];
        let mut centre = [0.5f32; FRAME];
        centre[FRAME - 1] = -1.0;
        let quiet = Some(&silence[..]);
        let [left, right] = fold([quiet, quiet, quiet, quiet, Some(&centre)]);
        assert_eq!(left, right);
        assert_eq!((left[0], left[FRAME - 1]), (0.5 * 0.707, -0.707));
        // Stereo output: the title has folded it already, and it stays so.
        let (l, r) = ([0.25f32; FRAME], [-0.125f32; FRAME]);
        assert_eq!(fold([Some(&l), Some(&r), quiet, quiet, quiet]), [l, r]);
        // The sides go to their own ends; a missing buffer is silence.
        let [left, right] = fold([None, Some(&r), Some(&l), None, None]);
        assert_eq!((left, right), (l, r));
    }

    /// A title group, as far as [`take`] reads it.
    fn group_of(buffers: &[*const f32]) -> Vec<usize> {
        let mut group = vec![0usize; GROUP_SIZE / size_of::<usize>()];
        for (i, &buffer) in buffers.iter().enumerate() {
            group[GROUP_BUFFERS / size_of::<usize>() + i] = buffer as usize;
        }
        group[GROUP_CHANNELS / size_of::<usize>()] = buffers.len();
        group
    }

    #[test]
    fn take_folds_the_pad_group_and_copies_pad_haptics() {
        let described = AtomicBool::new(false);
        let taken = |buffers: &[*const f32]| {
            let ring = Mutex::new(Some(Ring::new(RING)));
            let group = group_of(buffers);
            // SAFETY: laid out as the title's group; its buffers live here.
            unsafe { take(group.as_ptr() as usize, &ring, None, &described, "test") };
            let mut out = [[0.0f32; 2]; FRAME];
            let got = ring.lock().unwrap().as_mut().unwrap().pop_into(&mut out);
            (got, out[0], out[FRAME - 1])
        };
        let (silence, a, b) = ([0.0f32; FRAME], [0.5f32; FRAME], [0.25f32; FRAME]);
        let (silence, a, b) = (silence.as_ptr(), a.as_ptr(), b.as_ptr());
        let none = std::ptr::null();
        let same = |frame| (FRAME, frame, frame);
        // `Pad` with surround output, with stereo output, and with a channel
        // the title's pool had no buffer for. The LFE is not read.
        let centre = [0.5 * 0.707; 2];
        assert_eq!(taken(&[silence, silence, silence, silence, a, b]), same(centre));
        assert_eq!(taken(&[a, b, silence, silence, silence, silence]), same([0.5, 0.25]));
        assert_eq!(taken(&[none, none, none, none, a, none]), same(centre));
        // The centre is the fifth channel: five are folded, four are not.
        assert_eq!(taken(&[silence, silence, silence, silence, a]), same(centre));
        assert_eq!(taken(&[a, b, a, a]), same([0.5, 0.25]));
        // `PadHaptics`: two channels, as they are; a one-channel group on
        // both sides; nothing without a buffer.
        assert_eq!(taken(&[a, b]), same([0.5, 0.25]));
        assert_eq!(taken(&[b]), same([0.25; 2]));
        assert_eq!(taken(&[a, none]).0, 0);
        assert_eq!(taken(&[]).0, 0);
    }

    #[test]
    fn route_table_entries_are_the_build_s() {
        // Route 6's entry is the fifth (the table starts at route 2), route
        // 7's the sixth; the register list holds 18 groups.
        assert_eq!(ROUTE_TABLE + (ROUTE_SPEAKER - ROUTE_FIRST) * 4, 0x674_f480);
        assert_eq!(ROUTE_TABLE + (ROUTE_HAPTICS - ROUTE_FIRST) * 4, 0x674_f484);
        assert_eq!(REGISTERED_MAX, 18);
        // The tail call's rel32 lands on register_group.
        let rel = i32::from_le_bytes(PAD_HAPTICS_TAIL_BYTES[1..].try_into().unwrap());
        assert_eq!(
            (PAD_HAPTICS_TAIL as i64 + 5 + i64::from(rel)) as usize,
            REGISTER_GROUP
        );
        // The rewrite's jump (after `mov edi, 2`) goes on to the lookup.
        let rel = i32::from_le_bytes(ROUTE_REWRITE_BYTES[6..].try_into().unwrap());
        assert_eq!(
            (ROUTE_REWRITE as i64 + 10 + i64::from(rel)) as usize,
            ROUTE_REWRITE_NEXT
        );
        // The route 6 branch is a `je` (rel32) to its own block, 0x144de6fbc.
        let rel = i32::from_le_bytes(ROUTE6_BRANCH_BYTES[2..].try_into().unwrap());
        assert_eq!(
            (ROUTE6_BRANCH as i64 + 6 + i64::from(rel)) as usize,
            0x4de_6fbc
        );
        assert_eq!(NOP6.len(), ROUTE6_BRANCH_BYTES.len());
    }

    #[test]
    fn police_radio_setting_parses() {
        assert!(parse_radio(""));
        assert!(parse_radio("1"));
        assert!(parse_radio(" on "));
        assert!(!parse_radio("0"));
        assert!(!parse_radio(" Off"));
        assert!(!parse_radio("false"));
    }

    #[test]
    fn default_on_switches_take_every_off_word_and_read_anything_else_as_on() {
        let on = |raw: Option<&str>| on_unless_off("LARP_TEST", raw);
        assert!(on(None), "unset: on");
        assert!(on(Some("")), "empty: on");
        assert!(on(Some(" 1 ")));
        assert!(on(Some("Yes")));
        for off in ["0", " off", "FALSE", "no"] {
            assert!(!on(Some(off)), "{off:?} is off");
        }
        assert!(on(Some("garbage")), "an unknown word reads as on");
    }

    #[test]
    fn radio_stub_is_laid_out_as_written() {
        let (at, flag, back) = (0x1_0000_0060usize, 0x1_0000_0048usize, 0x1_40b9_a3c6usize);
        let c = radio_stub(at, flag, back).unwrap();
        // The store it replaces, first.
        assert_eq!(c[..9], RADIO_GROUP_STORE_BYTES);
        // The test reads the flag.
        let disp = i32::from_le_bytes(c[11..15].try_into().unwrap()) as i64;
        assert_eq!(at as i64 + 19 + disp, flag as i64);
        // `je` skips exactly the route store, to the jump back.
        assert_eq!((c[19], 21 + c[20] as usize), (0x74, 30));
        assert_eq!(
            c[21..30],
            [0x41, 0xc6, 0x84, 0x24, 0x94, 0x03, 0x00, 0x00, 6]
        );
        assert_eq!(c[30..36], [0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(
            u64::from_le_bytes(c[36..44].try_into().unwrap()),
            back as u64
        );
        // The title goes on at `mov rax, [rsi+0x20]`, right after the store.
        assert_eq!(RADIO_GROUP_STORE_NEXT, 0xb9_a3c6);
        assert!(radio_stub(0x1_0000_0000, 0x4_0000_0000, back).is_none());
    }

    #[test]
    fn speaker_gain_from_the_environment_is_clamped_like_the_live_setter() {
        let db = |text: Option<&str>| 20.0 * speaker_gain_from_text(text).log10();
        assert!(db(None).abs() < 1e-4, "unset: 0 dB");
        assert!(db(Some("garbage")).abs() < 1e-4, "not a number: 0 dB");
        assert!(db(Some("inf")).abs() < 1e-4, "not finite: 0 dB");
        assert!((db(Some(" -6 ")) + 6.0).abs() < 1e-3);
        assert!((db(Some("+24")) - 6.0).abs() < 1e-3, "clamped to +6 dB");
        assert!((db(Some("-60")) + 24.0).abs() < 1e-3, "clamped to -24 dB");
    }

    #[test]
    fn live_speaker_gain_is_linear_and_clamped() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let gain = || f32::from_bits(SPK_GAIN.load(Ordering::Relaxed));
        set_speaker_gain_db(-6.0);
        assert!((gain() - 0.501).abs() < 0.001);
        set_speaker_gain_db(f32::NAN);
        assert!((gain() - 0.501).abs() < 0.001, "ignored");
        set_speaker_gain_db(100.0);
        assert!((gain() - 1.995).abs() < 0.001, "clamped to +6 dB");
        set_speaker_gain_db(0.0);
        assert_eq!(gain(), 1.0);
    }

    #[test]
    fn a_pad_without_a_hid_reader_leaves_its_sounds_on_the_tv() {
        // SDL has the pad: nothing sends its channels 1 and 2 to the speaker.
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        SPEAKER.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        PLAYING.store(true, Ordering::Release);
        assert_eq!(route_six(), 2);
        let reader = speaker_reader();
        assert_eq!(route_six(), 6);
        drop(reader);
        assert_eq!(route_six(), 2);
        PLAYING.store(false, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
    }

    #[test]
    fn pulling_the_pad_out_sends_its_sounds_back_and_plugging_it_in_brings_them() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let _reader = speaker_reader();
        RADIO.store(true, Ordering::Relaxed);
        SPEAKER.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Release);
        // Playing on the pad (the player's guard sets this and refreshes).
        PLAYING.store(true, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        // Pulled out: the endpoint fails, the player's guard drops.
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        PLAYING.store(false, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (2, 0, false)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "a playing radio stops"
        );
        // Plugged in again: the player finds the endpoint and plays.
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        PLAYING.store(true, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "the radio comes back"
        );
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        refresh_route_six();
    }

    #[test]
    fn turning_the_speaker_off_sends_route_six_to_the_tv() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let _reader = speaker_reader();
        RADIO.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Release);
        PLAYING.store(true, Ordering::Release);
        set_speaker("1");
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        set_speaker("0");
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (2, 0, false)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "the radio restarts, silent"
        );
        set_speaker("1");
        assert_eq!(route_six(), 6);
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        refresh_route_six();
    }

    #[test]
    fn each_emitter_restarts_once_per_change() {
        let mut seen = Vec::new();
        assert!(
            !radio_needs_restart(&mut seen, 0x10, 0),
            "nothing changed yet"
        );
        assert!(radio_needs_restart(&mut seen, 0x10, 1));
        assert!(!radio_needs_restart(&mut seen, 0x10, 1));
        assert!(radio_needs_restart(&mut seen, 0x20, 1));
        assert!(radio_needs_restart(&mut seen, 0x10, 2));
        assert!(!radio_needs_restart(&mut seen, 0x10, 2));
        for e in 0..100 {
            radio_needs_restart(&mut seen, 0x1000 + e, 2);
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn police_radio_only_while_the_speaker_plays() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let _reader = speaker_reader();
        RADIO.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        SPEAKER.store(true, Ordering::Relaxed);
        PLAYING.store(false, Ordering::Release);
        assert!(!radio_on());
        PLAYING.store(true, Ordering::Release);
        assert!(radio_on());
        refresh_route_six();
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        set_police_radio("0");
        assert!(!radio_on());
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "a change restarts the radio"
        );
        set_police_radio("1");
        assert!(radio_on());
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
    }

    #[test]
    fn route_six_stays_on_the_tv_unless_the_speaker_plays() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let _reader = speaker_reader();
        PAD_GROUP.store(0, Ordering::Release);
        PLAYING.store(true, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "no Pad group yet");
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        assert_eq!(speaker_route(0, 6, 0), 23);
        assert_eq!(route_six(), 6, "the voice path keeps route 6");
        PLAYING.store(false, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "no endpoint playing");
        assert_eq!(route_six(), 2, "the Xbox build's own rewrite");
        PLAYING.store(true, Ordering::Release);
        SPEAKER.store(false, Ordering::Relaxed);
        assert_eq!(speaker_route(0, 6, 0), 0, "LARP_DS_SPEAKER=0");
        SPEAKER.store(true, Ordering::Relaxed);
        ACTIVE.store(false, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "haptics off");
        PAD_GROUP.store(0, Ordering::Release);
        PLAYING.store(false, Ordering::Release);
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_names() {
        assert!(player::is_dualsense(
            "Speakers (DualSense Wireless Controller)"
        ));
        assert!(player::is_dualsense(
            "Speakers (DualSense Edge Wireless Controller)"
        ));
        assert!(player::is_dualsense("Speakers (Wireless Controller)"));
        assert!(!player::is_dualsense("Speakers (Realtek(R) Audio)"));
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_selection_skips_failing_and_stereo_endpoints_to_reach_usb_4ch() {
        let candidates = vec![
            (0u32, "Speakers (Realtek(R) Audio)".to_owned()),
            (1u32, "Speakers (Wireless Controller)".to_owned()),
            (2u32, "Headset (Wireless Controller)".to_owned()),
            (3u32, "Speakers (DualSense Wireless Controller)".to_owned()),
        ];
        let picked = player::select_endpoint(
            candidates,
            |&id, _| match id {
                1 => Err("AUDCLNT_E_DEVICE_INVALIDATED"),
                2 => Ok(2),
                3 => Ok(4),
                other => panic!("non-DualSense endpoint {other} should not be probed"),
            },
            |&id, _| Ok(id),
        );
        assert_eq!(
            picked,
            Some((3u32, "Speakers (DualSense Wireless Controller)".to_owned()))
        );

        // When every matching candidate fails or is non-4-channel, returns None cleanly.
        let none = player::select_endpoint(
            vec![
                (10u32, "Speakers (Wireless Controller)".to_owned()),
                (11u32, "Headset (DualSense Wireless Controller)".to_owned()),
            ],
            |&id, _| if id == 10 { Err("unavailable") } else { Ok(2) },
            |&id, _| -> Result<u32, &str> { panic!("endpoint {id} should not be started") },
        );
        assert_eq!(none, None);
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_selection_tries_the_next_4ch_endpoint_when_the_first_fails_to_start() {
        let candidates = vec![
            (1u32, "Speakers (Wireless Controller)".to_owned()),
            (2u32, "Speakers (DualSense Wireless Controller)".to_owned()),
            (3u32, "Headset (DualSense Wireless Controller)".to_owned()),
        ];
        let mut started = Vec::new();
        let picked = player::select_endpoint(
            candidates,
            |_, _| Ok::<u16, &str>(4),
            |&id, _| {
                started.push(id);
                if id == 1 {
                    Err("AUDCLNT_E_DEVICE_INVALIDATED")
                } else {
                    Ok(id * 10)
                }
            },
        );
        assert_eq!(
            picked,
            Some((20u32, "Speakers (DualSense Wireless Controller)".to_owned())),
            "the second 4-channel endpoint plays when the first does not start"
        );
        assert_eq!(started, [1, 2], "none is started after one plays");

        // Every 4-channel endpoint failing to start leaves none, each tried once.
        let mut tried = Vec::new();
        let none = player::select_endpoint(
            vec![
                (5u32, "Speakers (Wireless Controller)".to_owned()),
                (6u32, "Speakers (DualSense Wireless Controller)".to_owned()),
            ],
            |_, _| Ok::<u16, &str>(4),
            |&id, _| -> Result<u32, &str> {
                tried.push(id);
                Err("AUDCLNT_E_DEVICE_IN_USE")
            },
        );
        assert_eq!(none, None);
        assert_eq!(tried, [5, 6]);
    }

    #[cfg(windows)]
    #[test]
    fn wake_player_interrupts_reconnect_wait_promptly() {
        use std::time::{Duration, Instant};

        let seq = wake_seq();
        let waker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            wake_player();
        });
        let started = Instant::now();
        wait_for_retry(seq, Duration::from_secs(3));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "retry wait should wake promptly on USB reconnect or shutdown"
        );
        waker.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn mixer_hook_respects_haptics_and_dualsense_modes() {
        use super::super::playstation::Mode;

        for mode in [Mode::Off, Mode::Auto, Mode::Both, Mode::Native] {
            let blocker = |raw| hook_disabled_by(parse_haptics_setting(raw), || mode);
            assert_eq!(blocker(Some("0")), Some(HookDisabledBy::Haptics));
            assert_eq!(blocker(Some("1")), None);
            for raw in [None, Some("auto")] {
                assert_eq!(
                    blocker(raw),
                    (mode == Mode::Off).then_some(HookDisabledBy::DualSense)
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn explicit_haptics_skips_dualsense_mode_lookup() {
        let mode = || -> super::super::playstation::Mode {
            panic!("only Auto should consult LARP_DUALSENSE")
        };
        assert_eq!(
            hook_disabled_by(HapticsSetting::Off, mode),
            Some(HookDisabledBy::Haptics)
        );
        assert_eq!(hook_disabled_by(HapticsSetting::ForceOn, mode), None);
    }

    #[test]
    fn haptics_env_parser_trims_whitespace() {
        assert_eq!(parse_haptics_setting(None), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("   ")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("0")), HapticsSetting::Off);
        // Windows cmd `set LARP_DS_HAPTICS=0 && ...` leaves a trailing space.
        assert_eq!(parse_haptics_setting(Some("0 ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some(" off ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("FALSE")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("1")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some("1 ")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some(" true ")), HapticsSetting::ForceOn);

        assert_eq!(parse_rumble_mix(None), DEFAULT_RUMBLE_MIX);
        assert_eq!(parse_rumble_mix(Some("0")), 0.0);
        assert_eq!(parse_rumble_mix(Some("off ")), 0.0);
        assert_eq!(parse_rumble_mix(Some("1.0")), 1.0);
        assert_eq!(parse_rumble_mix(Some("5.0")), 1.5);
        assert_eq!(parse_rumble_mix(Some("nan")), DEFAULT_RUMBLE_MIX);
    }

    #[test]
    fn live_gain_updates_linear_scale_and_clamps() {
        set_gain_db(0.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.0).abs() < 1e-5);
        set_gain_db(6.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.995_262).abs() < 1e-4);
        set_gain_db(100.0);
        let max_scale = 10f32.powf(24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - max_scale).abs() < 1e-4);
        set_gain_db(-100.0);
        let min_scale = 10f32.powf(-24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
        set_gain_db(f32::NAN);
        set_gain_db(f32::INFINITY);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
    }

    #[test]
    fn one_bluetooth_pad_takes_the_stream_until_it_lets_go() {
        let owner = AtomicU64::new(0);
        assert!(take_turn(&owner, 7), "the first pad takes it");
        assert!(take_turn(&owner, 7), "and keeps it");
        assert!(!take_turn(&owner, 9), "a second pad does not share it");
        let _ = owner.compare_exchange(7, 0, Ordering::AcqRel, Ordering::Acquire);
        assert!(
            take_turn(&owner, 9),
            "the second takes it once the first lets go"
        );
    }

    #[test]
    fn the_bluetooth_stream_is_off_only_when_asked() {
        for on in [None, Some(""), Some("1"), Some("on"), Some("auto"), Some("1 ")] {
            assert!(bt_allowed_from(on), "{on:?} leaves it on");
        }
        for off in [Some("0"), Some("off"), Some("OFF"), Some("false"), Some("no"), Some("0 ")] {
            assert!(!bt_allowed_from(off), "{off:?} turns it off");
        }
    }

    #[test]
    fn the_start_gain_is_clamped_like_the_live_one() {
        let db = |db: f32| 10f32.powf(db / 20.0);
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(gain_from_text(Some("40")), db(24.0)));
        assert!(close(gain_from_text(Some("-100")), db(-24.0)));
        assert!(close(gain_from_text(Some(" 8 ")), db(8.0)));
        assert!(close(gain_from_text(Some("0")), 1.0));
        for junk in [None, Some(""), Some("x"), Some("NaN"), Some("inf")] {
            assert!(close(gain_from_text(junk), db(DEFAULT_GAIN_DB)), "{junk:?}");
        }
    }

    #[test]
    fn the_bluetooth_gain_follows_the_actuators_unless_set() {
        let db = |db: f32| 10f32.powf(db / 20.0);
        let close = |a: Option<f32>, b: f32| a.is_some_and(|a| (a - b).abs() < 1e-4);
        assert!(close(bt_gain_from_text(Some("8")), db(8.0)));
        assert!(close(bt_gain_from_text(Some(" -6 ")), db(-6.0)));
        assert!(close(bt_gain_from_text(Some("40")), db(24.0)), "clamped like the actuators");
        for unset in [None, Some(""), Some("x"), Some("NaN"), Some("inf")] {
            assert_eq!(bt_gain_from_text(unset), None, "{unset:?}");
        }
    }
}
