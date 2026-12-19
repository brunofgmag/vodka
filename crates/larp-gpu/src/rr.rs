//! DLSS Ray Reconstruction (`NVSDK_NGX_Feature_SuperSamplingDenoising = 13`) in place of
//! DLSS Super Resolution when `LARP_RR=1` or `settings.ini` enables `ray_reconstruction`.
//!
//! Converts the title's G-buffer targets into linear diffuse albedo (`RGBA16F`),
//! integrated specular albedo (`RGBA16F`, `EnvBRDFApprox2`), and world-space normals + linear
//! roughness (`RGBA16F`, decoded from 24-bit octahedral normals and `1 - gloss`). Falls back to
//! DLSS Super Resolution transparently on any frame whose G-buffer or HDR input is absent.

mod convert;
pub(crate) mod gbuffer;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_LIST_TYPE_DIRECT, ID3D12Resource};

use crate::host::HostList;

pub const BUILT_IN: &str = "pass:29/28/28/28/34/28,albedo:0,specular:2f0sq,normals:1oct24,roughness:1gloss";

const FFX_HDR: u32 = 1 << 0;
const GIVE_UP_AFTER: u64 = 30;

// Tequila 94e3ef8 lets fades reuse guides for up to 600 frames. These
// caches hold title addresses, not resource identities. Allow a tighter
// window but never extend the existing four-frame lifetime.
const MAX_FRESH_FRAMES: u64 = 4;

fn guide_age_limit(value: &str) -> u64 {
    value.trim().parse::<u64>().unwrap_or(MAX_FRESH_FRAMES).clamp(1, MAX_FRESH_FRAMES)
}

fn fresh_frames() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| guide_age_limit(&std::env::var("LARP_RR_FRESH_FRAMES").unwrap_or_default()))
}

/// Override from `settings.rs`: 0 = unset (use env), 1 = off, 2 = on.
static ASKED_OVERRIDE: AtomicU8 = AtomicU8::new(0);
static GIVEN_UP: AtomicBool = AtomicBool::new(false);
static FAILED_IN_A_ROW: AtomicU64 = AtomicU64::new(0);
static SIZES_SEEN: AtomicU64 = AtomicU64::new(0);
static UPSCALER_SEEN: AtomicU64 = AtomicU64::new(0);
static USED: AtomicU64 = AtomicU64::new(0);
static FELL_BACK: AtomicU64 = AtomicU64::new(0);
static LAST_TAKEN: AtomicU8 = AtomicU8::new(0);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static HIT: Mutex<Option<(usize, u64)>> = Mutex::new(None);
static LOBE: Mutex<Option<(usize, u64)>> = Mutex::new(None);
static VIEW: Mutex<Option<(View, u64)>> = Mutex::new(None);

fn env_flag(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    let t = v.trim();
    if t.eq_ignore_ascii_case("1") || t.eq_ignore_ascii_case("on") || t.eq_ignore_ascii_case("true") {
        Some(true)
    } else if t.eq_ignore_ascii_case("0") || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

pub fn ask(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    let was = asked();
    ASKED_OVERRIDE.store(code, Relaxed);
    let now = asked();
    if was != now {
        start_again();
    }
    if !now {
        release_guides();
    }
}

fn start_again() {
    FAILED_IN_A_ROW.store(0, Relaxed);
    if GIVEN_UP.swap(false, Relaxed) {
        tracing::info!("Ray Reconstruction: failures forgotten, tried again");
    }
}

pub(crate) fn on_size_changed(sizes: u64) {
    if SIZES_SEEN.swap(sizes, Relaxed) != sizes {
        start_again();
    }
}

pub(crate) fn on_upscaler_changed(upscaler: u64) {
    if UPSCALER_SEEN.swap(upscaler, Relaxed) != upscaler {
        start_again();
    }
}

fn on_graphics_queue(kind: Option<u32>) -> bool {
    kind == Some(D3D12_COMMAND_LIST_TYPE_DIRECT.0 as u32)
}

pub fn asked() -> bool {
    match ASKED_OVERRIDE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            static ENV: OnceLock<bool> = OnceLock::new();
            *ENV.get_or_init(|| env_flag("LARP_RR").or_else(|| env_flag("DARNER_RR")).unwrap_or(false))
        }
    }
}

pub(crate) fn ready() -> bool {
    asked() && crate::dlss::rr_available() && !GIVEN_UP.load(Relaxed)
}

pub fn status() -> String {
    if !crate::dlss::rr_available() {
        return "Unavailable (NGX SuperSamplingDenoising missing; check bin/dlss/nvngx_dlssd.dll).".to_owned();
    }
    if GIVEN_UP.load(Relaxed) {
        return "Fell back to DLSS SR after driver refusals; it tries again when the size, the upscaler or this switch changes.".to_owned();
    }
    if !asked() {
        return "Off (DLSS Super Resolution active).".to_owned();
    }
    let used = USED.load(Relaxed);
    let fell = FELL_BACK.load(Relaxed);
    if used > 0 {
        format!("Active ({used} upscalings, {fell} SR fallbacks).")
    } else {
        "On (waiting for G-buffer pass).".to_owned()
    }
}

pub(crate) fn preset() -> u32 {
    static PRESET: OnceLock<u32> = OnceLock::new();
    *PRESET.get_or_init(|| {
        let raw = std::env::var("LARP_RR_PRESET").unwrap_or_default();
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => 0,
            "a" => 1,
            "b" => 2,
            "c" => 3,
            "d" => 4,
            "e" => 5,
            "f" => 6,
            "g" => 7,
            "j" => 10,
            "k" => 11,
            "l" => 12,
            "m" => 13,
            _ => 6,
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Roughness {
    Packed,
    Slot(usize),
    Gloss(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Normals {
    Plain,
    Oct24,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Specular {
    Albedo,
    F0,
    F0Squared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Map {
    pub pass: Vec<u32>,
    pub albedo: usize,
    pub specular: usize,
    pub specular_kind: Specular,
    pub normals: usize,
    pub normals_kind: Normals,
    pub roughness: Roughness,
    pub specular_motion: Option<usize>,
}

fn slot_and_suffix(key: &str, value: &str) -> Result<(usize, String), String> {
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    let slot = value[..digits].parse::<usize>().map_err(|_| format!("{key}: `{value}` is not a slot number"))?;
    Ok((slot, value[digits..].trim().to_ascii_lowercase()))
}

impl Map {
    pub(crate) fn parse(spec: &str) -> Result<Map, String> {
        let mut pass = None;
        let (mut albedo, mut specular, mut normals, mut roughness, mut specular_motion) = (None, None, None, None, None);
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part.split_once(':').ok_or_else(|| format!("`{part}` is not key:value"))?;
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            let plain = |v: &str| match slot_and_suffix(&key, v)? {
                (n, s) if s.is_empty() => Ok(n),
                (_, s) => Err(format!("{key}: `{s}` after the slot means nothing here")),
            };
            match key.as_str() {
                "pass" => {
                    let formats = value
                        .split('/')
                        .map(|f| match f.trim() {
                            "_" => Ok(0),
                            f => f.parse::<u32>().map_err(|_| format!("pass: `{f}` is not a format number")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    pass = Some(formats);
                }
                "albedo" => albedo = Some(plain(value)?),
                "specular" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Specular::Albedo,
                        "f0" => Specular::F0,
                        "f0sq" => Specular::F0Squared,
                        _ => return Err(format!("specular: `{s}` is not f0 or f0sq")),
                    };
                    specular = Some((n, kind));
                }
                "normals" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Normals::Plain,
                        "oct24" => Normals::Oct24,
                        _ => return Err(format!("normals: `{s}` is not oct24")),
                    };
                    normals = Some((n, kind));
                }
                "roughness" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    if !matches!(s.as_str(), "" | "a" | "gloss") {
                        return Err(format!("roughness: `{s}` is not a or gloss"));
                    }
                    roughness = Some((n, s));
                }
                "specmv" => specular_motion = Some(plain(value)?),
                _ => return Err(format!("unknown key `{key}`")),
            }
        }
        let missing = |name: &str| format!("no {name}");
        let pass = pass.ok_or_else(|| missing("pass"))?;
        let albedo = albedo.ok_or_else(|| missing("albedo"))?;
        let (specular, specular_kind) = specular.ok_or_else(|| missing("specular"))?;
        let (normals, normals_kind) = normals.ok_or_else(|| missing("normals"))?;
        let (rough_slot, how) = roughness.ok_or_else(|| missing("roughness"))?;
        let red_free = normals_kind == Normals::Oct24;
        let roughness = match (how.as_str(), rough_slot == normals) {
            ("a", true) if red_free => return Err(format!("roughness:{rough_slot}a conflicts with oct24 normals")),
            ("a", true) => Roughness::Packed,
            ("a", false) => return Err(format!("roughness:{rough_slot}a must match normals slot ({normals})")),
            (_, true) if !red_free => return Err(format!("roughness:{rough_slot} collides with plain normals")),
            ("gloss", _) => Roughness::Gloss(rough_slot),
            _ => Roughness::Slot(rough_slot),
        };
        let map = Map { pass, albedo, specular, specular_kind, normals, normals_kind, roughness, specular_motion };
        for (name, slot) in map.slots() {
            match map.pass.get(slot) {
                None => return Err(format!("{name}:{slot}: slot past pass length {}", map.pass.len())),
                Some(0) => return Err(format!("{name}:{slot}: null slot")),
                Some(_) => {}
            }
        }
        Ok(map)
    }

    fn slots(&self) -> impl Iterator<Item = (&'static str, usize)> {
        let roughness = match self.roughness {
            Roughness::Packed => None,
            Roughness::Slot(s) | Roughness::Gloss(s) => Some(("roughness", s)),
        };
        [("albedo", self.albedo), ("specular", self.specular), ("normals", self.normals)]
            .into_iter()
            .chain(roughness)
            .chain(self.specular_motion.map(|s| ("specmv", s)))
    }

    fn roughness_slot(&self) -> usize {
        match self.roughness {
            Roughness::Packed => self.normals,
            Roughness::Slot(s) | Roughness::Gloss(s) => s,
        }
    }

    pub(crate) fn converts(&self) -> bool {
        self.normals_kind != Normals::Plain
            || self.specular_kind != Specular::Albedo
            || matches!(self.roughness, Roughness::Gloss(_))
            || self.roughness_slot() == self.normals && self.roughness != Roughness::Packed
            || self.pass.get(self.albedo).is_some_and(|&f| srgb(f))
    }

    // Conversion always packs roughness into the normals texture.
    fn guide_layout(&self) -> (bool, bool) {
        let converted = self.converts();
        (converted, converted || self.roughness == Roughness::Packed)
    }

    fn plain_normals_refused(&self, format: u32) -> Option<String> {
        (self.normals_kind == Normals::Plain && !matches!(format, 2 | 6 | 10))
            .then(|| format!("format {format} is not RGB32F, RGBA16F or RGBA32F"))
    }
}

fn map() -> Option<Result<&'static Map, &'static str>> {
    static MAP: OnceLock<Option<Result<Map, String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let raw = std::env::var("LARP_RR_GBUFFER")
            .or_else(|_| std::env::var("DARNER_RR_GBUFFER"))
            .ok();
        let spec = raw.as_deref().unwrap_or(BUILT_IN).trim();
        if spec.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(Map::parse(spec))
        }
    })
    .as_ref()
    .map(|r| r.as_ref().map_err(String::as_str))
}

fn srgb(format: u32) -> bool {
    matches!(format, 29 | 72 | 75 | 78 | 91 | 93 | 99)
}

pub(crate) fn typeless(format: u32) -> bool {
    // 83 (BC5_UNORM) is typed; its typeless twin is 82. The depth/stencil
    // typeless formats (21, 44, 46) never back a G-buffer colour slot.
    matches!(format, 1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 90 | 92 | 94 | 97)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct View {
    pub world_to_view: [[f32; 4]; 4],
    pub view_to_world: [[f32; 4]; 4],
    pub position: [f32; 3],
    pub scale: [f32; 2],
}

impl View {
    pub(crate) fn of_camera(camera: &crate::dlssfg::View) -> View {
        let mut view_to_world = crate::dlssfg::single(&camera.to_world);
        let [x, y, z, _] = view_to_world[3];
        view_to_world[3] = [0.0, 0.0, 0.0, 1.0];
        View {
            world_to_view: crate::dlssfg::single(&camera.from_world),
            view_to_world,
            position: [x, y, z],
            scale: [camera.to_clip[0][0] as f32, camera.to_clip[1][1] as f32],
        }
    }

    pub(crate) fn of_constants(words: &[u32]) -> Option<View> {
        if words.len() < 51 {
            return None;
        }
        let w = |i: usize| f32::from_bits(words[i]);
        let block = |at: usize| -> [[f32; 4]; 4] { std::array::from_fn(|r| std::array::from_fn(|c| w(at + r * 4 + c))) };
        let (rotation, inverse) = (block(0), block(32));
        let dot = |a: &[f32; 4], b: &[f32; 4]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let rotation_rows = (0..3).all(|i| {
            (0..3).all(|j| (dot(&rotation[i], &rotation[j]) - f32::from(u8::from(i == j))).abs() < 1e-3) && rotation[i][3] == 0.0
        });
        let no_translation = rotation[3] == [0.0, 0.0, 0.0, 1.0] && inverse[3] == [0.0, 0.0, 0.0, 1.0];
        let transposed = (0..3).all(|i| (0..3).all(|j| (rotation[i][j] - inverse[j][i]).abs() < 1e-4));
        let scale = [w(16), w(21)].map(|s| if s.is_finite() && s > 0.0 { s } else { 0.0 });
        if !(rotation_rows && no_translation && transposed) {
            return None;
        }
        let position = [w(48), w(49), w(50)];
        if !position.iter().all(|p| p.is_finite()) {
            return None;
        }
        let mut world_to_view = rotation;
        // Row-vector convention (`v_row * M`): row 3 holds `-pos * R` so `[pos, 1] * WTV == [0, 0, 0, 1]`.
        for j in 0..3 {
            world_to_view[3][j] = -(position[0] * rotation[0][j] + position[1] * rotation[1][j] + position[2] * rotation[2][j]);
        }
        world_to_view[3][3] = 1.0;
        Some(View { world_to_view, view_to_world: inverse, position, scale })
    }
}

pub(crate) fn note_view(words: &[u32]) {
    if let Some(view) = View::of_constants(words) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(forward = ?view.view_to_world[2], position = ?view.position, "Ray Reconstruction: captured camera view");
        }
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((view, crate::queue::presented() + 1));
    }
}

pub(crate) fn note_hit_distance(resource: usize) {
    *HIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((resource, crate::queue::presented() + 1));
}

pub(crate) const SPECULAR_LOBE_PROGRAM: &str = "f0c91b4d2578f5bf";
pub(crate) const SPECULAR_LOBE_ENTRY_DWORDS: u32 = 3 * 8;

pub(crate) fn note_specular_lobe(resource: usize) {
    *LOBE.lock().unwrap_or_else(|e| e.into_inner()) = Some((resource, crate::queue::presented() + 1));
}

/// Whether `LARP_RR_<name>` (or `DARNER_RR_<name>`) turns a part of the
/// guides off: read once, as the environment is the launch's.
fn turned_off(cell: &OnceLock<bool>, larp: &str, darner: Option<&str>) -> bool {
    *cell.get_or_init(|| env_flag(larp).or_else(|| darner.and_then(env_flag)) == Some(false))
}

fn camera_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_CAMERA", None)
}

fn translation_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_TRANSLATION", None)
}

fn hit_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_HIT", Some("DARNER_RR_HIT"))
}

fn lobe_wanted(flag: Option<bool>) -> bool {
    flag == Some(true)
}

fn lobe_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| lobe_wanted(env_flag("LARP_RR_LOBE")))
}

pub(crate) fn camera_view(planes: [f32; 2], fov: f32, depth_inverted: bool) -> Option<View> {
    crate::dlssfg::dispatch_view(planes, fov, depth_inverted).as_ref().map(View::of_camera)
}

fn probed_view(fresh: &std::ops::RangeInclusive<u64>) -> Option<View> {
    let (v, frame) = (*VIEW.lock().unwrap_or_else(|e| e.into_inner()))?;
    if !fresh.contains(&frame) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(frame, "Ray Reconstruction: camera view ignored as stale; not passed to this frame (said once)");
        }
        return None;
    }
    Some(v)
}

fn view(camera: Option<View>, fresh: &std::ops::RangeInclusive<u64>) -> Option<View> {
    if camera_off() {
        return None;
    }
    let from_title = camera.is_some();
    let v = camera.or_else(|| probed_view(fresh));
    note_view_source(ViewSource::of(from_title, v.is_some()));
    let mut v = v?;
    if translation_off() {
        v.world_to_view[3] = [0.0, 0.0, 0.0, 1.0];
    }
    Some(v)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ViewSource {
    Title = 1,
    Probe = 2,
    None = 3,
}

impl ViewSource {
    fn of(from_title: bool, found: bool) -> ViewSource {
        match (from_title, found) {
            (true, _) => ViewSource::Title,
            (false, true) => ViewSource::Probe,
            (false, false) => ViewSource::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ViewSource::Title => "the title's viewport record",
            ViewSource::Probe => "the probed reflection dispatch",
            ViewSource::None => "nowhere (no camera matrices passed)",
        }
    }
}

static VIEW_SOURCE: AtomicU8 = AtomicU8::new(0);
static VIEW_SOURCE_CHANGES: AtomicU64 = AtomicU64::new(0);

fn note_view_source(source: ViewSource) {
    if VIEW_SOURCE.swap(source as u8, Relaxed) == source as u8 {
        return;
    }
    let changes = VIEW_SOURCE_CHANGES.fetch_add(1, Relaxed) + 1;
    if changes <= 10 || changes.is_multiple_of(1000) {
        tracing::info!(changes, "Ray Reconstruction: camera matrices from {}", source.label());
    }
}

// Both SR and RR call took() on success. This survives the periodic reset
// of the DLSS diagnostics counters, including during a G-buffer probe.
fn has_evaluated() -> bool {
    LAST_TAKEN.load(Relaxed) != 0
}

pub(crate) fn switching(by_rr: bool) -> bool {
    let want = if by_rr { 2 } else { 1 };
    let last = LAST_TAKEN.load(Relaxed);
    last != 0 && last != want
}

pub(crate) fn took(by_rr: bool) {
    let want = if by_rr { 2 } else { 1 };
    let before = LAST_TAKEN.swap(want, Relaxed);
    if before != 0 && before != want {
        let switches = SWITCHES.fetch_add(1, Relaxed) + 1;
        if switches <= 10 || switches.is_multiple_of(100) {
            tracing::info!(switches, to = if by_rr { "Ray Reconstruction" } else { "DLSS SR" }, "DLSS: switched denoiser");
        }
    }
}

pub(crate) fn eval_succeeded() {
    FAILED_IN_A_ROW.store(0, Relaxed);
    USED.fetch_add(1, Relaxed);
}

pub(crate) fn creation_failed() {
    let _ = fallback("NGX could not create the Ray Reconstruction feature");
}

// The dispatch reset arrives after this frame's bindings. Keep them on
// a camera cut, but discard every address before a target rebuild.
pub(crate) fn reset_guides(cut: bool) {
    let kept = gbuffer::reset(cut);
    let gone = |frame: &u64| kept.is_none_or(|kept| *frame < kept);
    let _ = HIT.lock().unwrap_or_else(|e| e.into_inner()).take_if(|(_, frame)| gone(frame));
    let _ = LOBE.lock().unwrap_or_else(|e| e.into_inner()).take_if(|(_, frame)| gone(frame));
    let _ = VIEW.lock().unwrap_or_else(|e| e.into_inner()).take_if(|(_, frame)| gone(frame));
}

pub(crate) fn release_guides() {
    reset_guides(false);
    convert::release_targets();
}

pub(crate) fn eval_failed(code: u32) {
    let _ = fallback(&format!("NGX EvaluateFeature refused Ray Reconstruction ({code:#x})"));
    if FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= GIVE_UP_AFTER && !GIVEN_UP.swap(true, Relaxed) {
        tracing::warn!("Ray Reconstruction: {GIVE_UP_AFTER} consecutive NGX refusals; falling back to DLSS SR until the render size, the upscaler or Ray Reconstruction's switch changes");
    }
}

pub(crate) struct Guides {
    pub albedo: ID3D12Resource,
    pub specular: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub roughness: Option<ID3D12Resource>,
    pub hit: Option<ID3D12Resource>,
    pub reactive: Option<ID3D12Resource>,
    pub specular_mv: Option<ID3D12Resource>,
    pub packed: bool,
    pub converted: bool,
    pub view: Option<View>,
    _held: Vec<crate::resource::Held>,
}

fn fallback(why: &str) -> Option<Guides> {
    FELL_BACK.fetch_add(1, Relaxed);
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        tracing::warn!(
            used = USED.load(Relaxed),
            fell_back = FELL_BACK.load(Relaxed),
            "Ray Reconstruction: {why}; DLSS SR upscales this frame"
        );
        why.clone_into(&mut last);
    }
    None
}

fn prepared_texture(
    list: &HostList,
    resource: usize,
    name: &str,
    held: &mut Vec<crate::resource::Held>,
    least: [u32; 2],
) -> Result<ID3D12Resource, String> {
    let Some(pinned) = crate::resource::held_texture(resource) else {
        return Err(format!("{name}: texture released"));
    };
    let this = pinned.get();
    held.push(pinned);
    let Some(tex) = crate::dlss::input_resource(list, this) else {
        return Err(format!("{name}: no host copy"));
    };
    // SAFETY: live D3D12 resource.
    let desc = unsafe { tex.GetDesc() };
    if desc.Width < u64::from(least[0]) || desc.Height < least[1] {
        return Err(format!("{name} is {}x{}, smaller than render {}x{}", desc.Width, desc.Height, least[0], least[1]));
    }
    list.keep(tex);
    Ok(tex.clone())
}

fn hit_texture(
    list: &HostList,
    fresh: &std::ops::RangeInclusive<u64>,
    held: &mut Vec<crate::resource::Held>,
) -> Option<ID3D12Resource> {
    if hit_off() {
        return None;
    }
    let noted = *HIT.lock().unwrap_or_else(|e| e.into_inner());
    let taken = noted
        .filter(|(_, frame)| fresh.contains(frame))
        .and_then(|(res, _)| prepared_texture(list, res, "specular hit distance", held, [1, 1]).ok())
        .filter(|tex| matches!(unsafe { tex.GetDesc() }.Format.0 as u32, 41 | 54));
    if taken.is_none() && noted.is_some() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("Ray Reconstruction: specular hit distance not taken (stale frame, unreadable, or not R32/R16 float); hit output absent (said once)");
        }
    }
    taken
}

fn lobe_format_taken(format: u32) -> bool {
    matches!(format, 2 | 10 | 11 | 24 | 28 | 87)
}

fn lobe_texture(
    list: &HostList,
    fresh: &std::ops::RangeInclusive<u64>,
    held: &mut Vec<crate::resource::Held>,
    render: [u32; 2],
) -> Option<ID3D12Resource> {
    if !lobe_on() {
        return None;
    }
    let noted = *LOBE.lock().unwrap_or_else(|e| e.into_inner());
    let prepared = noted
        .filter(|(_, frame)| fresh.contains(frame))
        .and_then(|(res, _)| prepared_texture(list, res, "specular lobe", held, render).ok());
    let format = prepared.as_ref().map(|t| unsafe { t.GetDesc() }.Format.0 as u32);
    static SAID_FORMAT: AtomicBool = AtomicBool::new(false);
    if let (Some(t), Some(format)) = (&prepared, format)
        && !SAID_FORMAT.swap(true, Relaxed)
    {
        let desc = unsafe { t.GetDesc() };
        tracing::info!(
            format,
            width = desc.Width,
            height = desc.Height,
            taken = lobe_format_taken(format),
            "Ray Reconstruction: specular lobe texture seen"
        );
    }
    let taken = prepared.filter(|_| format.is_some_and(lobe_format_taken));
    if taken.is_none() && noted.is_some() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("Ray Reconstruction: specular lobe not taken (stale frame, smaller than the render size, or not a 4-channel unorm/float format); G-buffer normals and roughness used (said once)");
        }
    }
    taken
}

pub(crate) fn gather(
    list: &HostList,
    render: [u32; 2],
    flags: u32,
    color: Option<&ID3D12Resource>,
    queue: Option<u32>,
    camera: impl FnOnce() -> Option<View>,
    refused: impl FnOnce(bool) -> bool,
) -> Option<Guides> {
    if !ready() {
        return None;
    }
    if !on_graphics_queue(queue) {
        return fallback("the title's command list is not a graphics (DIRECT) one");
    }
    let map = match map() {
        None => return fallback("LARP_RR_GBUFFER=none disables G-buffer detection"),
        Some(Err(why)) => return fallback(&format!("LARP_RR_GBUFFER invalid: {why}")),
        Some(Ok(map)) => map,
    };
    if flags & FFX_HDR == 0 {
        return fallback("colour input is not HDR");
    }
    let now = crate::queue::presented() + 1;
    let bound = if let Some(bound) = gbuffer::latest_for(render) {
        bound
    } else if let Some(other) = gbuffer::latest() {
        return fallback(&format!(
            "G-buffer size {}x{} != render {}x{}",
            other.size[0], other.size[1], render[0], render[1]
        ));
    } else {
        return fallback(&format!("G-buffer {} not yet seen", gbuffer::pass_key(&map.pass)));
    };
    let limit = fresh_frames();
    let fresh = now.saturating_sub(limit)..=now;
    if !fresh.contains(&bound.frame) {
        return fallback(&format!("G-buffer {} not bound in the last {limit} frames", gbuffer::pass_key(&map.pass)));
    }
    let (converted, packed) = map.guide_layout();
    if refused(packed) {
        creation_failed();
        return None;
    }
    let mut held = Vec::new();
    let hit_tex = hit_texture(list, &fresh, &mut held);

    let mut slot_tex = |slot: usize, name: &str| -> Result<ID3D12Resource, String> {
        let &addr = bound.slots.get(slot).ok_or_else(|| format!("{name}: slot {slot} missing"))?;
        prepared_texture(list, addr, name, &mut held, render)
    };
    let view = view(camera(), &fresh);
    if converted {
        let mut cache: Vec<(usize, ID3D12Resource)> = Vec::new();
        let mut get_slot = |slot: usize, name: &str| -> Result<ID3D12Resource, String> {
            if let Some((_, t)) = cache.iter().find(|(s, _)| *s == slot) {
                return Ok(t.clone());
            }
            let t = slot_tex(slot, name)?;
            cache.push((slot, t.clone()));
            Ok(t)
        };
        let albedo_in = match get_slot(map.albedo, "albedo") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let normals_in = match get_slot(map.normals, "normals") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let rough_in = match get_slot(map.roughness_slot(), "roughness") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let specular_in = match get_slot(map.specular, "specular") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let inputs = [
            convert::Input { texture: &albedo_in, view_format: map.pass[map.albedo] },
            convert::Input { texture: &normals_in, view_format: map.pass[map.normals] },
            convert::Input { texture: &rough_in, view_format: map.pass[map.roughness_slot()] },
            convert::Input { texture: &specular_in, view_format: map.pass[map.specular] },
        ];
        if let Some(why) = map.plain_normals_refused(convert::view_format(&inputs[1]).0 as u32) {
            return fallback(&format!("normals: {why}"));
        }
        // Known divergence: the converted path keeps specular motion vectors only in
        // the RG-float formats (16 = R32G32_FLOAT, 34 = R16G16_FLOAT), while the
        // non-converted path accepts a specular-motion slot in any format. The
        // difference is intentional and left unchanged; recorded here for readers.
        let specular_mv = map
            .specular_motion
            .and_then(|slot| slot_tex(slot, "specular motion vectors").ok())
            .filter(|t| matches!(unsafe { t.GetDesc() }.Format.0, 16 | 34));
        if map.specular_motion.is_some() && specular_mv.is_none() {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!("Ray Reconstruction: specular motion vectors not taken (slot unreadable, or format is not R32G32/R16G16 float); none passed to RR (said once)");
            }
        }
        let lobe = lobe_texture(list, &fresh, &mut held, render);
        let made = match convert::record(list, render, convert::Kinds::of(map), &inputs, hit_tex.as_ref(), lobe.as_ref(), color, view) {
            Ok(m) => m,
            Err(why) => return fallback(&why),
        };
        // The hit distance and reactive mask are made only where their input is.
        let convert::Outputs { albedo, specular, normals, hit, reactive } = made;
        return Some(Guides {
            albedo,
            specular,
            normals,
            roughness: None,
            hit,
            reactive,
            specular_mv,
            packed,
            converted,
            view,
            _held: held,
        });
    }
    let albedo = match slot_tex(map.albedo, "albedo") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let specular = match slot_tex(map.specular, "specular") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let normals = match slot_tex(map.normals, "normals") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let roughness = match map.roughness {
        Roughness::Packed => None,
        Roughness::Slot(s) | Roughness::Gloss(s) => match slot_tex(s, "roughness") {
            Ok(t) => Some(t),
            Err(why) => return fallback(&why),
        },
    };
    // Accepts any format here; the converted path above restricts to RG-float (16 | 34).
    let specular_mv = map.specular_motion.and_then(|s| slot_tex(s, "specular motion vectors").ok());
    let had_hit = hit_tex.is_some();
    let hit = hit_tex.filter(|t| {
        // SAFETY: live texture.
        let desc = unsafe { t.GetDesc() };
        desc.Width >= u64::from(render[0]) && desc.Height >= render[1]
    });
    if hit.is_none() && had_hit {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("Ray Reconstruction: specular hit distance dropped; smaller than the render size (said once)");
        }
    }
    Some(Guides {
        albedo,
        specular,
        normals,
        roughness,
        hit,
        reactive: None,
        specular_mv,
        packed,
        converted,
        view,
        _held: held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_override_can_only_shorten_the_guide_lifetime() {
        for value in ["", "invalid", "-1", "4", "30", "600"] {
            assert_eq!(guide_age_limit(value), 4);
        }
        assert_eq!(guide_age_limit(" 2 "), 2);
        assert_eq!(guide_age_limit("0"), 1);
    }

    #[test]
    fn typeless_separates_typeless_from_typed_formats() {
        // BC5 family: 82 is the typeless head, 83 (BC5_UNORM) is typed.
        assert!(typeless(82));
        assert!(!typeless(83));
        // Genuine typeless colour formats.
        assert!(typeless(9)); // R16G16B16A16_TYPELESS
        assert!(typeless(33)); // R16G16_TYPELESS
        assert!(typeless(53)); // R16_TYPELESS
        assert!(typeless(90)); // B8G8R8A8_TYPELESS
        // Typed formats are not typeless.
        assert!(!typeless(2)); // R32G32B32A32_FLOAT
        assert!(!typeless(6)); // R32G32B32_FLOAT
        assert!(!typeless(10)); // R16G16B16A16_FLOAT
        assert!(!typeless(41)); // R32_FLOAT
        assert!(!typeless(54)); // R16_FLOAT
    }

    #[test]
    fn built_in_map_matches_default_gbuffer() {
        let map = Map::parse(BUILT_IN).unwrap();
        assert_eq!(map.pass, vec![29, 28, 28, 28, 34, 28]);
        assert_eq!((map.albedo, map.specular, map.normals), (0, 2, 1));
        assert_eq!((map.normals_kind, map.specular_kind, map.roughness), (Normals::Oct24, Specular::F0Squared, Roughness::Gloss(1)));
        assert!(map.converts());
        assert_eq!(map.roughness_slot(), 1);
    }

    #[test]
    fn guide_layout_matches_the_textures_submitted_to_ngx() {
        assert_eq!(Map::parse(BUILT_IN).unwrap().guide_layout(), (true, true));
        for (roughness, packed) in [("2a", true), ("3", false)] {
            let spec =
                format!("pass:10/10/10/41,albedo:0,specular:1,normals:2,roughness:{roughness}");
            assert_eq!(Map::parse(&spec).unwrap().guide_layout(), (false, packed));
        }
    }

    #[test]
    fn invalid_mapped_slots_are_rejected_including_optional_inputs() {
        for (suffix, expected) in [
            ("roughness:1", "roughness:1: null slot"),
            ("roughness:3gloss", "roughness:3: slot past pass length 3"),
            ("roughness:0a,specmv:1", "specmv:1: null slot"),
            ("roughness:0a,specmv:3", "specmv:3: slot past pass length 3"),
        ] {
            let spec = format!("pass:10/_/28,albedo:2,specular:2,normals:0,{suffix}");
            assert_eq!(Map::parse(&spec).unwrap_err(), expected);
        }
    }

    #[test]
    fn switching_triggers_reset_only_when_changing_mode() {
        LAST_TAKEN.store(0, Relaxed);
        assert!(!has_evaluated());
        assert!(!switching(true) && !switching(false));
        took(false);
        assert!(has_evaluated());
        assert!(!switching(false));
        assert!(switching(true));
        took(true);
        assert!(has_evaluated());
        assert!(!switching(true));
        assert!(switching(false));
        LAST_TAKEN.store(0, Relaxed);
    }

    #[test]
    fn default_rr_preset_is_f() {
        assert_eq!(preset(), 6);
    }

    #[test]
    fn the_lobe_is_read_only_through_a_linear_four_channel_format() {
        for format in [2, 10, 11, 24, 28, 87] {
            assert!(lobe_format_taken(format), "{format}");
        }
        for format in [27, 29, 88, 91, 41, 54] {
            assert!(!lobe_format_taken(format), "{format}");
        }
    }

    #[test]
    fn the_specular_lobe_guide_waits_for_an_explicit_yes() {
        assert!(!lobe_wanted(None));
        assert!(!lobe_wanted(Some(false)));
        assert!(lobe_wanted(Some(true)));
    }

    #[test]
    fn the_title_camera_is_named_before_the_probe() {
        assert_eq!(ViewSource::of(true, true), ViewSource::Title);
        assert_eq!(ViewSource::of(false, true), ViewSource::Probe);
        assert_eq!(ViewSource::of(false, false), ViewSource::None);
    }

    #[test]
    fn view_world_to_view_maps_camera_position_to_origin() {
        // 90-deg yaw rotation around Z: view_to_world rows, world_to_view = transpose.
        let r = [
            [0.0f32, -1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let inv = [
            [0.0f32, 1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let pos = [12.5f32, -34.25, 7.75];
        let mut words = vec![0u32; 51];
        for row in 0..4 {
            for col in 0..4 {
                words[row * 4 + col] = r[row][col].to_bits();
                words[32 + row * 4 + col] = inv[row][col].to_bits();
            }
        }
        words[16] = 1.0f32.to_bits();
        words[21] = 1.0f32.to_bits();
        words[48] = pos[0].to_bits();
        words[49] = pos[1].to_bits();
        words[50] = pos[2].to_bits();

        let view = View::of_constants(&words).expect("valid camera constants");
        let p = [pos[0], pos[1], pos[2], 1.0f32];
        let mut transformed = [0.0f32; 4];
        for j in 0..4 {
            transformed[j] = (0..4).map(|i| p[i] * view.world_to_view[i][j]).sum();
        }
        for (actual, expected) in transformed.iter().zip([0.0f32, 0.0, 0.0, 1.0]) {
            assert!((actual - expected).abs() < 1e-5, "got {transformed:?}");
        }
    }

    static GLOBALS: Mutex<()> = Mutex::new(());

    fn globals() -> std::sync::MutexGuard<'static, ()> {
        GLOBALS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn give_up() {
        for _ in 0..GIVE_UP_AFTER {
            eval_failed(0);
        }
        assert!(GIVEN_UP.load(Relaxed));
    }

    #[test]
    fn switching_ray_reconstruction_either_way_forgives_the_give_up() {
        let _guard = globals();
        for (first, then) in [(false, true), (true, false)] {
            ask(Some(first));
            give_up();
            ask(Some(first));
            assert!(GIVEN_UP.load(Relaxed), "asking for what is already asked forgives nothing");
            ask(Some(then));
            assert!(!GIVEN_UP.load(Relaxed));
            assert_eq!(FAILED_IN_A_ROW.load(Relaxed), 0);
        }
        ask(None);
    }

    #[test]
    fn a_new_render_size_forgives_the_give_up() {
        let _guard = globals();
        on_size_changed(100);
        give_up();
        on_size_changed(100);
        assert!(GIVEN_UP.load(Relaxed), "the same sizes forgive nothing");
        on_size_changed(200);
        assert!(!GIVEN_UP.load(Relaxed));
        assert_eq!(FAILED_IN_A_ROW.load(Relaxed), 0);
    }

    #[test]
    fn a_new_upscaler_forgives_the_give_up() {
        let _guard = globals();
        on_upscaler_changed(1);
        give_up();
        on_upscaler_changed(1);
        assert!(GIVEN_UP.load(Relaxed), "the same upscaler forgives nothing");
        on_upscaler_changed(2);
        assert!(!GIVEN_UP.load(Relaxed));
        assert_eq!(FAILED_IN_A_ROW.load(Relaxed), 0);
    }

    #[test]
    fn forgiving_restarts_the_count_of_failures_before_a_give_up() {
        let _guard = globals();
        on_size_changed(300);
        for _ in 0..GIVE_UP_AFTER - 1 {
            eval_failed(0);
        }
        on_size_changed(400);
        for _ in 0..GIVE_UP_AFTER - 1 {
            eval_failed(0);
        }
        assert!(!GIVEN_UP.load(Relaxed), "{} failures in a row, then a new size, then as many again", GIVE_UP_AFTER - 1);
        eval_failed(0);
        assert!(GIVEN_UP.load(Relaxed), "the count carries on past that");
        on_size_changed(500);
    }

    #[test]
    fn only_a_graphics_queue_list_may_write_the_guides() {
        use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY};
        assert!(on_graphics_queue(Some(D3D12_COMMAND_LIST_TYPE_DIRECT.0 as u32)));
        assert!(!on_graphics_queue(Some(D3D12_COMMAND_LIST_TYPE_COMPUTE.0 as u32)));
        assert!(!on_graphics_queue(Some(D3D12_COMMAND_LIST_TYPE_COPY.0 as u32)));
        assert!(!on_graphics_queue(None));
    }

    fn known_camera() -> (crate::dlssfg::Camera, [f32; 3], [[f32; 3]; 3]) {
        let (right, up, back) = ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let at = [12.5, -34.25, 7.75];
        let row = |v: [f32; 3], w: f32| [v[0], v[1], v[2], w];
        let camera = crate::dlssfg::Camera {
            matrix: [row(right, 0.0), row(up, 0.0), row(back, 0.0), row(at, 1.0)],
            near: 0.1,
            far: 1000.0,
            fov_degrees: 60.0,
            aspect: 16.0 / 9.0,
        };
        (camera, at, [right, up, back])
    }

    fn known_view() -> View {
        let (camera, _, _) = known_camera();
        let dispatched = crate::dlssfg::View::of_dispatch(&camera, [0.1, 1000.0], 60f32.to_radians(), false).expect("a valid camera");
        View::of_camera(&dispatched)
    }

    fn through(point: [f32; 3], m: &[[f32; 4]; 4]) -> [f32; 4] {
        let p = [point[0], point[1], point[2], 1.0];
        std::array::from_fn(|j| (0..4).map(|i| p[i] * m[i][j]).sum())
    }

    fn assert_near(actual: &[f32], expected: &[f32]) {
        assert!(actual.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-4), "got {actual:?}, want {expected:?}");
    }

    #[test]
    fn the_title_camera_makes_the_view_ray_reconstruction_expects() {
        let (_, at, [right, up, back]) = known_camera();
        let view = known_view();
        let offset = |axis: [f32; 3], by: f32| [0, 1, 2].map(|i| at[i] + axis[i] * by);
        assert_near(&through(at, &view.world_to_view), &[0.0, 0.0, 0.0, 1.0]);
        assert_near(&through(offset(right, 2.0), &view.world_to_view), &[2.0, 0.0, 0.0, 1.0]);
        assert_near(&through(offset(up, 5.0), &view.world_to_view), &[0.0, 5.0, 0.0, 1.0]);
        assert_near(&through(offset(back, -3.0), &view.world_to_view), &[0.0, 0.0, -3.0, 1.0]);
        for (row, axis) in [right, up, back].into_iter().enumerate() {
            assert_near(&view.view_to_world[row][..3], &axis);
            assert_eq!(view.view_to_world[row][3], 0.0);
        }
        assert_eq!(view.view_to_world[3], [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(view.position, at);
        let half = 30f32.to_radians().tan();
        assert_near(&view.scale, &[1.0 / (half * 16.0 / 9.0), 1.0 / half]);
    }

    #[test]
    fn a_camera_the_dispatch_does_not_name_gives_no_view() {
        let (camera, _, _) = known_camera();
        let fov = 60f32.to_radians();
        let of = |planes, fov| crate::dlssfg::View::of_dispatch(&camera, planes, fov, false);
        assert!(of([0.1, 1000.0], fov).is_some());
        assert!(of([1000.0, 0.1], fov).is_some(), "the planes may come either way round");
        assert!(of([0.1, 500.0], fov).is_none(), "another far plane");
        assert!(of([0.2, 1000.0], fov).is_none(), "another near plane");
        assert!(of([0.1, 1000.0], 70f32.to_radians()).is_none(), "another field of view");
    }

    #[test]
    fn the_title_camera_and_the_dispatch_probe_make_the_same_view() {
        let view = known_view();
        let mut words = vec![0u32; 51];
        for row in 0..3 {
            for col in 0..4 {
                words[row * 4 + col] = view.world_to_view[row][col].to_bits();
                words[32 + row * 4 + col] = view.view_to_world[row][col].to_bits();
            }
        }
        words[15] = 1.0f32.to_bits();
        words[47] = 1.0f32.to_bits();
        words[16] = view.scale[0].to_bits();
        words[21] = view.scale[1].to_bits();
        for i in 0..3 {
            words[48 + i] = view.position[i].to_bits();
        }
        let probed = View::of_constants(&words).expect("probe constants of the same camera");
        for row in 0..4 {
            assert_near(&probed.world_to_view[row], &view.world_to_view[row]);
            assert_near(&probed.view_to_world[row], &view.view_to_world[row]);
        }
        assert_near(&probed.position, &view.position);
        assert_near(&probed.scale, &view.scale);
    }

    #[test]
    fn the_title_camera_comes_before_the_dispatch_probe() {
        let _guard = globals();
        let camera = known_view();
        let probed = View { position: [1.0, 2.0, 3.0], ..camera };
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((probed, 5));
        assert_eq!(view(Some(camera), &(4..=6)), Some(camera));
        assert_eq!(view(None, &(4..=6)), Some(probed), "the probe is the fallback");
        assert_eq!(view(None, &(7..=9)), None, "a stale probe is no fallback");
        assert_eq!(view(Some(camera), &(7..=9)), Some(camera), "the camera does not go stale with the probe");
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = None;
        assert_eq!(view(None, &(4..=6)), None);
    }
}
