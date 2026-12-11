//! Static samplers given to the host's driver in one order in every run.
//!
//! The driver gives each distinct static sampler a place in a table of the
//! device's when a root signature with it is made, first come first served,
//! and a compiled pipeline holds its samplers' places. So does its cached
//! blob (`super::blobs`), and the driver takes the blob in a later run
//! whatever the places are then: the pipeline samples through other samplers,
//! with no error. The pipeline workers' order differs from run to run, so a
//! first start was right and the next ones showed blocky shadows and dark
//! skin (larpcity/larp #1858, #3431; gamingwithhomie/larp #1554, #1607;
//! Linux: #1007).
//!
//! Measured on an RTX 5080, driver 617.42: a compute pipeline loaded from its
//! blob read 0.800 for 0.500 with one to thirty other samplers made before
//! its own, and 0.500 with its samplers made first in a fixed order.
//!
//! Under Wine, vkd3d-proton's descriptor-heap path (its default on NVIDIA)
//! only describes a root signature's static samplers to the driver, which
//! gives a sampler its place when the first pipeline that samples through it
//! is compiled, so root signatures do not fix the places there. A blob or a
//! driver cache entry made with other places is compiled again. The order is
//! kept there on every GPU.
//!
//! So the samplers are made right after the device, before anything else has
//! one, in one order, and kept ([`prime`]): the title's ([`TITLE`]), then
//! under Wine those met outside it in earlier runs, in the order of a list
//! kept beside the blobs ([`list`]). On native Windows (NVIDIA only) each is
//! made in a root signature, under Wine in a compute pipeline of its own. A
//! sampler's place is its index in that order, and the places are part of a
//! blob's name ([`places`]): blobs written in another order are not read. A
//! sampler met later gets a place of this run's own, and so do the names of
//! its pipelines; under Wine it is added to the list and has its place from
//! the next start on, unless a listed sampler was refused this start (the
//! order then ends before that one, and nothing is added after it).
//!
//! So is a [`GENERATION`]: blobs with static samplers written before it are
//! not read either, and their pipelines are compiled again, once, in the same
//! order and places.
//!
//! The layer's own static samplers (`crate::sharpen`, `crate::mvfg`,
//! `crate::planes`) are made after [`prime`] and never named by place: they
//! come after the ordered ones and move none of them.
//!
//! The same idea as Darner's static sampler order (TrustNo1/Darner,
//! GPL-3.0-or-later) and its Wine version in larpcity/larp #1008.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use larp_shader::emit::StaticSampler;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};

mod list;

/// Filter, the three address modes, LOD bias (bits), anisotropy, comparison,
/// border, least and greatest LOD (bits).
type Words = [u32; 10];

/// Every static sampler of the title's shaders and of `shaders/replace`.
/// Append only: an entry's index is its place, which blobs are named by.
const TITLE: [Words; 27] = [
    [0x15, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x4, 0x4, 0x3, 0x0, 0x1, 0x4, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x3, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x3, 0x3, 0x3, 0x0, 0x1, 0x4, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x4, 0x4, 0x4, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x8, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x2, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0xbf000000, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    // #3431: the last two pixel-shader samplers (linear mirror, point clamp/clamp/wrap).
    [0x15, 0x2, 0x2, 0x2, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
];

/// Part of the name of every blob with static samplers ([`places`]). Bumped
/// when a release must pass over the blobs with static samplers written
/// before it, without touching the serialized root signatures or the
/// driver's own shader cache.
const GENERATION: u32 = 1;

/// How the driver is given a sampler for it to take its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    /// In a root signature (native Windows).
    RootSignature,
    /// In a compute pipeline that samples through it (Wine).
    Pipeline,
}

/// This run's order, set by [`prime`] where the order matters (NVIDIA on
/// native Windows, every GPU under Wine).
struct Order {
    /// How the samplers are given to the driver.
    method: Method,
    /// The samplers in the places every run gives them ([`every_run`]).
    every_run: Vec<Words>,
    /// The order as read at the start, the title's samplers and refused
    /// ones included: a sampler in it is never listed again.
    read: Vec<Words>,
    /// What [`identity`] says.
    identity: Vec<u8>,
    /// Whether newly met samplers are added to the list ([`Kept`]).
    listing: bool,
    made: Mutex<Made>,
}

/// The samplers made, by place, and what they were made in: kept, so that
/// the driver keeps the places.
struct Made {
    samplers: Vec<Words>,
    _roots: Vec<ID3D12RootSignature>,
    _pipelines: Vec<ID3D12PipelineState>,
}

// SAFETY: D3D12 objects are free-threaded; these are only held.
unsafe impl Send for Made {}

static ORDER: OnceLock<Order> = OnceLock::new();

/// Makes the samplers in their order. Called right after the device is
/// made, before anything else has a static sampler.
pub(crate) fn prime(device: &ID3D12Device) {
    let Some(method) = method(crate::host::on_wine(), || nvidia(device)) else {
        return;
    };
    let every_run = every_run(&match method {
        Method::RootSignature => title_at_16(crate::sampler::aniso_16()),
        Method::Pipeline => list::read(),
    });
    let began = Instant::now();
    let mut made = Made {
        samplers: Vec::new(),
        _roots: Vec::new(),
        _pipelines: Vec::new(),
    };
    for (at, w) in every_run.iter().enumerate() {
        let Err(e) = made.make(device, w, method) else {
            continue;
        };
        let why = refused(method, at);
        tracing::warn!(error = %e, sampler = ?w, "static samplers: {}", why.said());
        let Some(order) = kept(why, &every_run, at) else {
            return;
        };
        set_order(method, order, every_run, made);
        return;
    }
    tracing::info!(
        samplers = every_run.len(),
        ?method,
        ms = began.elapsed().as_millis() as u64,
        "static samplers: made first, in a fixed order"
    );
    set_order(method, whole(method, &every_run), every_run, made);
}

/// Sets this run's [`Order`]: `keep` of the order `read`, with `made` the
/// objects the driver was given its samplers in.
fn set_order(method: Method, keep: Kept, read: Vec<Words>, mut made: Made) {
    made.samplers.clone_from(&keep.every_run);
    let _ = ORDER.set(Order {
        method,
        every_run: keep.every_run,
        read,
        identity: keep.identity,
        listing: keep.listing,
        made: Mutex::new(made),
    });
}

/// What [`prime`] keeps of the order when the driver refused one of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// No order: blobs are named without places. Under Wine, places taken
    /// in another order only cost compiles, never wrong sampling.
    Unordered,
    /// The order up to the refused one: the title's places stay every
    /// run's, and a listed sampler refused at every start costs only its
    /// own and later listed ones' places.
    Prefix,
    /// No place is every run's: the driver's places for the ones made are
    /// not recorded, and on native Windows a blob is read whatever its
    /// places, so every name is this run's own.
    RunOwn,
}

impl Refused {
    /// The log line's words for it.
    fn said(self) -> &'static str {
        match self {
            Refused::Unordered => "one of the title's was refused, the order is not kept this run",
            Refused::Prefix => "a listed one was refused, the order ends before it this run",
            Refused::RunOwn => "one was refused, pipelines with any are not kept",
        }
    }
}

/// What [`prime`] keeps when `method` was refused the order's sampler at
/// `at`.
fn refused(method: Method, at: usize) -> Refused {
    match method {
        Method::RootSignature => Refused::RunOwn,
        Method::Pipeline if at < TITLE.len() => Refused::Unordered,
        Method::Pipeline => Refused::Prefix,
    }
}

/// The order [`prime`] keeps: [`whole`]'s or [`kept`]'s.
#[derive(Debug, PartialEq, Eq)]
struct Kept {
    /// The samplers in the places every run gives them.
    every_run: Vec<Words>,
    /// What [`identity`] says.
    identity: Vec<u8>,
    /// Whether newly met samplers are added to the list: under Wine with
    /// the order whole. After a refusal a sampler added would sit past the
    /// refused one and never get a place.
    listing: bool,
}

/// What [`prime`] keeps when the driver took `every_run` whole.
fn whole(method: Method, every_run: &[Words]) -> Kept {
    Kept {
        every_run: every_run.to_vec(),
        identity: identity_of(every_run),
        listing: method == Method::Pipeline,
    }
}

/// What is kept of `every_run` when its sampler at `at` was `refused`:
/// `None` for no order.
fn kept(refused: Refused, every_run: &[Words], at: usize) -> Option<Kept> {
    match refused {
        Refused::Unordered => None,
        Refused::Prefix => Some(Kept {
            every_run: every_run[..at].to_vec(),
            identity: identity_of(&every_run[..at]),
            listing: false,
        }),
        Refused::RunOwn => Some(Kept {
            every_run: Vec::new(),
            identity: b"this run's places".to_vec(),
            listing: false,
        }),
    }
}

/// How the samplers are given to the driver: in pipelines under Wine on
/// every GPU, in root signatures on native Windows with NVIDIA's driver;
/// `None` where the order is not kept.
fn method(wine: bool, nvidia: impl FnOnce() -> bool) -> Option<Method> {
    if wine {
        Some(Method::Pipeline)
    } else {
        nvidia().then_some(Method::RootSignature)
    }
}

/// The order every run starts with: [`TITLE`], then those of `listed` not in
/// it, each once, in their order.
fn every_run(listed: &[Words]) -> Vec<Words> {
    let mut order = TITLE.to_vec();
    for w in listed {
        if !order.contains(w) {
            order.push(*w);
        }
    }
    order
}

/// The title's samplers as `LARP_ANISO_16` gives them to the host
/// (`crate::sampler::static_sampler`), in their order, or none without it.
/// On native Windows [`every_run`] puts the anisotropic ones at 16x after
/// [`TITLE`], so their pipelines keep their places from run to run. Under
/// Wine the list does it, from the start after the one that met them.
fn title_at_16(aniso_16: bool) -> Vec<Words> {
    if !aniso_16 {
        return Vec::new();
    }
    TITLE
        .iter()
        .map(|w| words(&crate::sampler::static_sampler(&sampler(w), true)))
        .collect()
}

/// What a blob's name takes for a pipeline's static samplers besides its
/// root signature ([`places`]). `super::blobs::name` asks for it, so no
/// name of a pipeline is made without it.
pub(crate) struct Places(Vec<u8>);

impl Places {
    /// The bytes for the blob's name.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// The places of a pipeline without static samplers.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self(Vec::new())
    }
}

/// The places of the samplers of a pipeline's stages (`stages`, each stage's
/// in its root signature's order). Empty where the order does not matter.
/// For a sampler not in this run's order the place is this run's own, and
/// so is the name: a later run never reads the blob. Call before the root
/// signature is made.
pub(crate) fn places(device: &ID3D12Device, stages: &[&[StaticSampler]]) -> Places {
    let Some(order) = ORDER.get().filter(|_| stages.iter().any(|s| !s.is_empty())) else {
        return Places(Vec::new());
    };
    let stages: Vec<Vec<Words>> = stages
        .iter()
        .map(|s| s.iter().map(words).collect())
        .collect();
    // Held while the met ones are made and listed: a sampler's index in
    // `made` is the place the driver gives it, and the list has one writer
    // in this process.
    let mut made = order.made.lock().unwrap_or_else(|e| e.into_inner());
    let named = name_places(&order.every_run, &mut made.samplers, &stages, run());
    let mut accepted = Vec::new();
    for w in &named.met {
        match made.make(device, w, order.method) {
            Ok(()) => accepted.push(*w),
            Err(e) => tracing::warn!(error = %e, sampler = ?w, "static samplers: refused"),
        }
    }
    let unlisted = if order.listing {
        unlisted(&accepted, &order.read)
    } else {
        Vec::new()
    };
    for w in &named.met {
        if unlisted.contains(w) {
            tracing::warn!(
                sampler = ?w,
                "static samplers: one not in the list, added to it; its pipelines keep their \
                 names from the next start on"
            );
        } else {
            tracing::warn!(
                sampler = ?w,
                "static samplers: one not in the order, its pipelines are compiled at every start"
            );
        }
    }
    if !unlisted.is_empty() {
        list::append(&unlisted);
    }
    if named.run_own {
        RUN_OWN.set(true);
    }
    Places(named.bytes)
}

/// Of the samplers the driver `accepted`, those not `read` from the list or
/// the title at the start: a refused one is never listed, so that a later
/// start does not stop its order at it.
fn unlisted(accepted: &[Words], read: &[Words]) -> Vec<Words> {
    accepted
        .iter()
        .filter(|w| !read.contains(w))
        .copied()
        .collect()
}

/// What [`name_places`] gives.
#[derive(Debug, Default, PartialEq, Eq)]
struct Named {
    /// The name's bytes.
    bytes: Vec<u8>,
    /// Whether they hold this run's own number.
    run_own: bool,
    /// The samplers met that were not made yet, in their order: their
    /// places are now at the end of `made`.
    met: Vec<Words>,
}

/// [`places`]' name for `stages`: per stage with samplers a tag and the
/// [`GENERATION`], then each sampler's place in `made` (the samplers made,
/// by place), and `run` after a place [`every_run`]'s order does not give it.
fn name_places(
    every_run: &[Words],
    made: &mut Vec<Words>,
    stages: &[Vec<Words>],
    run: u128,
) -> Named {
    let mut named = Named::default();
    for stage in stages.iter().filter(|s| !s.is_empty()) {
        named.bytes.extend(b"sampler places");
        named.bytes.extend(GENERATION.to_le_bytes());
        for w in stage {
            let place = made.iter().position(|m| m == w).unwrap_or_else(|| {
                made.push(*w);
                named.met.push(*w);
                made.len() - 1
            });
            named.bytes.extend((place as u32).to_le_bytes());
            if every_run.get(place) != Some(w) {
                named.bytes.extend(run.to_le_bytes());
                named.run_own = true;
            }
        }
    }
    named
}

thread_local! {
    /// A name [`places`] made on this thread since [`take_run_own`] holds
    /// this run's own number.
    static RUN_OWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a name [`places`] made on this thread since the last call holds
/// this run's own number: its blob is never read in a later run, which must
/// not pass the pipeline over for it (`super::manifest`).
pub(crate) fn take_run_own() -> bool {
    RUN_OWN.replace(false)
}

/// What [`places`] puts in this run's names, for the identity of the
/// pipelines' warm manifest (`super::manifest`): nothing where the order does
/// not matter, the order's places when [`prime`] made it whole or up to a
/// refused listed sampler ([`identity_of`]), or this run's own places when
/// it refused one on native Windows.
pub(crate) fn identity() -> &'static [u8] {
    ORDER.get().map_or(b"unordered", |o| &o.identity)
}

/// [`identity`] for the order `every_run` made whole: the samplers past
/// [`TITLE`] are part of it, so a list changed between runs is another one.
fn identity_of(every_run: &[Words]) -> Vec<u8> {
    let mut identity = b"title places".to_vec();
    for w in every_run.get(TITLE.len()..).unwrap_or_default() {
        identity.extend(w.iter().flat_map(|v| v.to_le_bytes()));
    }
    identity
}

/// A number of this run's own.
fn run() -> u128 {
    static RUN: OnceLock<u128> = OnceLock::new();
    *RUN.get_or_init(|| std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos()) ^ u128::from(std::process::id()) << 96)
}

fn nvidia(device: &ID3D12Device) -> bool {
    // SAFETY: plain calls on live objects.
    unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .is_ok_and(|d| d.VendorId == 0x10de)
    }
}

fn sampler(w: &Words) -> StaticSampler {
    StaticSampler {
        filter: w[0],
        address: [w[1], w[2], w[3]],
        mip_lod_bias: f32::from_bits(w[4]),
        max_anisotropy: w[5],
        comparison: w[6],
        border: w[7],
        min_lod: f32::from_bits(w[8]),
        max_lod: f32::from_bits(w[9]),
    }
}

fn words(s: &StaticSampler) -> Words {
    let [u, v, w] = s.address;
    [
        s.filter,
        u,
        v,
        w,
        s.mip_lod_bias.to_bits(),
        s.max_anisotropy,
        s.comparison,
        s.border,
        s.min_lod.to_bits(),
        s.max_lod.to_bits(),
    ]
}

impl Made {
    /// Gives the driver `w` by `method`, and keeps what it was made in.
    fn make(
        &mut self,
        device: &ID3D12Device,
        w: &Words,
        method: Method,
    ) -> windows::core::Result<()> {
        match method {
            Method::RootSignature => self._roots.push(root_with(device, w)?),
            Method::Pipeline => {
                let (root, pipeline) = pipeline_with(device, w)?;
                self._roots.push(root);
                self._pipelines.push(pipeline);
            }
        }
        Ok(())
    }
}

/// `w` as the host is given it, at `s0`, seen by every stage.
fn sampler_desc(w: &Words) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(w[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(w[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(w[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(w[3] as i32),
        MipLODBias: f32::from_bits(w[4]),
        MaxAnisotropy: w[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(w[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(w[7] as i32),
        MinLOD: f32::from_bits(w[8]),
        MaxLOD: f32::from_bits(w[9]),
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

/// A root signature with the one static sampler `w`.
fn root_with(device: &ID3D12Device, w: &Words) -> windows::core::Result<ID3D12RootSignature> {
    let sampler = sampler_desc(w);
    let desc = D3D12_ROOT_SIGNATURE_DESC { NumStaticSamplers: 1, pStaticSamplers: &sampler, ..Default::default() };
    // SAFETY: the description points at `sampler`, which lives through the
    // call; the blob is read before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

/// [`pipeline_with`]'s shaders: one samples through `s0`, the other compares
/// through it (for a sampler with a comparison filter); either writes what it
/// read, so that the compiler keeps the sampler.
const SAMPLE_SOURCE: &str = r"
Texture2D<float4> t : register(t0);
RWByteAddressBuffer o : register(u0);
SamplerState s : register(s0);
[numthreads(1, 1, 1)]
void main() { o.Store(0, asuint(t.SampleLevel(s, float2(0.5, 0.5), 0.0).x)); }
";
const COMPARE_SOURCE: &str = r"
Texture2D<float> t : register(t0);
RWByteAddressBuffer o : register(u0);
SamplerComparisonState s : register(s0);
[numthreads(1, 1, 1)]
void main() { o.Store(0, asuint(t.SampleCmpLevelZero(s, float2(0.5, 0.5), 0.5))); }
";

/// The code of [`pipeline_with`]'s shader, compiled once per process.
fn sampling_code(compare: bool) -> Option<&'static [u8]> {
    static SAMPLE: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    static COMPARE: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    let (cell, source) = if compare {
        (&COMPARE, COMPARE_SOURCE)
    } else {
        (&SAMPLE, SAMPLE_SOURCE)
    };
    cell.get_or_init(|| {
        crate::host::compile(
            source,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )
        .inspect_err(|e| {
            tracing::warn!(
                error = %e,
                compare,
                "static samplers: the pipelines' shader did not compile"
            )
        })
        .ok()
    })
    .as_deref()
}

/// A compute pipeline that samples through the one static sampler `w`, and
/// its root signature: under vkd3d-proton the driver gives `w` its place
/// when it compiles it. Never run.
fn pipeline_with(
    device: &ID3D12Device,
    w: &Words,
) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
    // The filter's reduction type (bits 7-8) is D3D12_FILTER_REDUCTION_TYPE_COMPARISON.
    let compare = (w[0] >> 7) & 3 == 1;
    let code = sampling_code(compare).ok_or_else(windows::core::Error::empty)?;
    let sampler = sampler_desc(w);
    let range = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 1,
                pStaticSamplers: &sampler,
                ..Default::default()
            },
        },
    };
    // SAFETY: the descriptions point at locals that live through the calls;
    // the blob is read in full before it is released; the pipeline's
    // description borrows `root` without a reference of its own, and `root`
    // outlives the call.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        let pipeline_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        };
        let pipeline = device.CreateComputePipelineState(&pipeline_desc)?;
        Ok((root, pipeline))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_titles_anisotropic_samplers_at_16x_follow_the_title_on_native_windows() {
        assert!(title_at_16(false).is_empty());
        let order = every_run(&title_at_16(true));
        assert_eq!(order[..TITLE.len()], TITLE);
        let added = &order[TITLE.len()..];
        assert_eq!(added.len(), 4, "[10], [14], [16] and [17] in one, [18]");
        let anisotropic = TITLE
            .iter()
            .filter(|w| crate::sampler::is_anisotropic(w[0]));
        for w in anisotropic {
            let mut at_16 = *w;
            at_16[5] = 16;
            assert!(added.contains(&at_16), "{w:x?}");
        }
        let mut made = order.clone();
        let named = name_places(&order, &mut made, &[added.to_vec()], 7);
        assert!(!named.run_own, "every run gives them their places");
        assert!(named.met.is_empty());
    }

    #[test]
    fn the_titles_samplers_are_distinct() {
        let distinct: std::collections::HashSet<_> = TITLE.iter().collect();
        assert_eq!(distinct.len(), TITLE.len());
    }

    /// A sampler outside [`TITLE`], told apart by its least LOD.
    fn other(n: u32) -> Words {
        [0x15, 3, 3, 3, 0, 1, 1, 0, n, 0x4140_0000]
    }

    const RUN: u128 = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321;

    /// The name bytes of one stage's samplers at `places`, with [`RUN`]
    /// after those flagged.
    fn expected(places: &[(u32, bool)]) -> Vec<u8> {
        let mut name = b"sampler places".to_vec();
        name.extend(GENERATION.to_le_bytes());
        for &(place, own) in places {
            name.extend(place.to_le_bytes());
            if own {
                name.extend(RUN.to_le_bytes());
            }
        }
        name
    }

    #[test]
    fn every_run_is_the_title_then_the_lists_others_each_once() {
        assert_eq!(every_run(&[]), TITLE);
        // A list may hold the title's samplers too, in the order met.
        let listed = [other(1), TITLE[3], other(2), TITLE[0], other(1)];
        assert_eq!(
            every_run(&listed),
            [&TITLE[..], &[other(1), other(2)]].concat()
        );
    }

    /// One [`places`] for both: the samplers of a list (Wine) come after the
    /// title's and leave the title's places, and so its names, as without a
    /// list (native Windows).
    #[test]
    fn the_titles_samplers_are_named_alike_with_a_list_and_without() {
        let native = every_run(&[]);
        let wine = every_run(&[other(1), other(2)]);
        for (i, w) in TITLE.iter().enumerate() {
            let stages = [vec![*w]];
            let without = name_places(&native, &mut native.clone(), &stages, RUN);
            let with = name_places(&wine, &mut wine.clone(), &stages, RUN);
            assert_eq!(without, with, "{i}");
            assert_eq!(without.bytes, expected(&[(i as u32, false)]));
            assert!(!without.run_own && without.met.is_empty());
        }
    }

    #[test]
    fn a_listed_sampler_has_its_place_from_the_start_of_every_run() {
        let order = every_run(&[other(1), other(2)]);
        let named = name_places(&order, &mut order.clone(), &[vec![other(2), TITLE[4]]], RUN);
        assert_eq!(
            named.bytes,
            expected(&[(TITLE.len() as u32 + 1, false), (4, false)])
        );
        assert!(!named.run_own);
    }

    #[test]
    fn a_sampler_met_later_has_a_place_of_this_runs_own() {
        let order = every_run(&[]);
        let mut made = order.clone();
        let stages = [vec![TITLE[1], other(7)], vec![other(7)]];
        let named = name_places(&order, &mut made, &stages, RUN);
        let place = TITLE.len() as u32;
        assert_eq!(
            named.bytes,
            [
                expected(&[(1, false), (place, true)]),
                expected(&[(place, true)])
            ]
            .concat()
        );
        assert!(named.run_own);
        assert_eq!(named.met, [other(7)], "made once");
        assert_eq!(made.len(), TITLE.len() + 1);
        // Made now: met no more, still this run's own.
        let again = name_places(&order, &mut made, &[vec![other(7)]], RUN);
        assert!(again.run_own && again.met.is_empty());
    }

    /// After a refusal on native Windows [`prime`] keeps no order: every
    /// name is this run's own, even one met at its every-run index.
    #[test]
    fn after_a_native_refusal_places_are_this_runs_own() {
        assert_eq!(refused(Method::RootSignature, 0), Refused::RunOwn);
        assert_eq!(refused(Method::RootSignature, TITLE.len()), Refused::RunOwn);
        let named = name_places(&[], &mut Vec::new(), &[vec![TITLE[3], TITLE[1]]], RUN);
        assert_eq!(named.bytes, expected(&[(0, true), (1, true)]));
        assert_eq!(named.met, [TITLE[3], TITLE[1]]);
    }

    /// Under Wine a refused title sampler drops the order; a refused listed
    /// one ends it there, and the title's places stay every run's. On
    /// native Windows no place is every run's after a refusal.
    #[test]
    fn a_refusal_keeps_the_order_before_a_listed_sampler_only() {
        let read = every_run(&[other(1), other(2), other(3)]);
        assert_eq!(refused(Method::Pipeline, 0), Refused::Unordered);
        assert_eq!(
            refused(Method::Pipeline, TITLE.len() - 1),
            Refused::Unordered
        );
        assert_eq!(kept(Refused::Unordered, &read, 3), None);
        let at = TITLE.len() + 1;
        assert_eq!(refused(Method::Pipeline, at), Refused::Prefix);
        let prefix = kept(Refused::Prefix, &read, at).expect("an order");
        assert_eq!(prefix.every_run, [&TITLE[..], &[other(1)]].concat());
        assert_eq!(prefix.identity, identity_of(&prefix.every_run));
        assert_ne!(prefix.identity, identity_of(&read));
        assert!(!prefix.listing, "nothing listed behind a refused one");
        let named = name_places(
            &prefix.every_run,
            &mut prefix.every_run.clone(),
            &[vec![TITLE[4], other(1), other(2)]],
            RUN,
        );
        let place = TITLE.len() as u32;
        assert_eq!(
            named.bytes,
            expected(&[(4, false), (place, false), (place + 1, true)])
        );
        let run_own = kept(Refused::RunOwn, &read, 3).expect("an order");
        assert!(run_own.every_run.is_empty());
        assert_eq!(run_own.identity, b"this run's places");
        assert!(!run_own.listing);
    }

    /// A whole order is kept as it is; only under Wine are new samplers
    /// listed.
    #[test]
    fn a_whole_order_lists_new_samplers_under_wine_only() {
        let read = every_run(&[other(1)]);
        let wine = whole(Method::Pipeline, &read);
        assert_eq!(wine.every_run, read);
        assert_eq!(wine.identity, identity_of(&read));
        assert!(wine.listing);
        assert!(!whole(Method::RootSignature, &TITLE).listing);
    }

    /// Only a sampler the driver took that the list and the title lack is
    /// listed; one already read (a refused one among them) is not again.
    #[test]
    fn only_new_samplers_are_listed() {
        let read = every_run(&[other(1)]);
        assert_eq!(
            unlisted(&[other(2), other(1), TITLE[0], other(3)], &read),
            [other(2), other(3)]
        );
        assert!(unlisted(&[], &read).is_empty());
    }

    #[test]
    fn stages_without_samplers_add_nothing() {
        let order = every_run(&[]);
        let named = name_places(
            &order,
            &mut order.clone(),
            &[vec![], vec![TITLE[2]], vec![]],
            RUN,
        );
        assert_eq!(named.bytes, expected(&[(2, false)]));
        assert_eq!(
            name_places(&order, &mut order.clone(), &[vec![], vec![]], RUN),
            Named::default()
        );
    }

    /// The places reach the blob's name: two pipelines alike but for a
    /// sampler's place are two blobs.
    #[test]
    fn a_blob_name_holds_the_places() {
        let order = every_run(&[]);
        let name = |w: Words| {
            let places = Places(name_places(&order, &mut order.clone(), &[vec![w]], RUN).bytes);
            super::super::blobs::name("compute", b"root", &places, &[b"dxil"], "")
        };
        assert_ne!(name(TITLE[0]), name(TITLE[1]));
        assert_ne!(
            name(TITLE[0]),
            super::super::blobs::name("compute", b"root", &Places::none(), &[b"dxil"], "")
        );
    }

    #[test]
    fn wine_orders_on_every_gpu_native_windows_on_nvidia_only() {
        assert_eq!(method(true, || false), Some(Method::Pipeline));
        assert_eq!(method(true, || true), Some(Method::Pipeline));
        assert_eq!(method(false, || true), Some(Method::RootSignature));
        assert_eq!(method(false, || false), None);
    }

    #[test]
    fn the_identity_is_the_orders() {
        assert_eq!(identity_of(&every_run(&[])), b"title places");
        let one = identity_of(&every_run(&[other(1)]));
        assert_ne!(one, b"title places");
        assert_ne!(one, identity_of(&every_run(&[other(2)])));
        assert_ne!(one, identity_of(&every_run(&[other(1), other(2)])));
    }

    #[test]
    fn a_sampler_reaches_the_host_as_the_title_gave_it() {
        let s = StaticSampler {
            filter: 0x55,
            address: [1, 2, 3],
            mip_lod_bias: -0.5,
            max_anisotropy: 4,
            comparison: 5,
            border: 2,
            min_lod: 1.0,
            max_lod: 12.0,
        };
        let d = sampler_desc(&words(&s));
        assert_eq!(
            (
                d.Filter.0,
                [d.AddressU.0, d.AddressV.0, d.AddressW.0],
                d.MipLODBias,
                d.MaxAnisotropy
            ),
            (0x55, [1, 2, 3], -0.5, 4)
        );
        assert_eq!(
            (d.ComparisonFunc.0, d.BorderColor.0, d.MinLOD, d.MaxLOD),
            (5, 2, 1.0, 12.0)
        );
    }

    /// Needs a GPU under Wine, or an NVIDIA card on native Windows, where
    /// [`prime`] makes the order: every sampler of it is accepted and has
    /// its index as its place; one not in it gets a name of this run's own.
    /// Skipped elsewhere.
    #[test]
    #[ignore = "needs a GPU under Wine, or an NVIDIA card on native Windows"]
    fn places_are_the_lists() {
        let device = &crate::host::host().expect("a device").device;
        if !crate::host::on_wine() && !nvidia(device) {
            assert_eq!(identity(), b"unordered");
            eprintln!("not NVIDIA on native Windows, static samplers are not primed; skipped");
            return;
        }
        // No pipeline cache folder here: no list, the title's order alone.
        assert_eq!(identity(), b"title places");
        let _ = take_run_own();
        for (i, w) in TITLE.iter().enumerate() {
            let name = places(device, &[&[sampler(w)]]);
            assert_eq!(
                name.bytes(),
                [b"sampler places".as_slice(), &GENERATION.to_le_bytes(), &(i as u32).to_le_bytes()].concat()
            );
            assert!(!take_run_own(), "a listed sampler's place is every run's");
        }
        let mut other = TITLE[0];
        other[4] = 0.25f32.to_bits();
        let name = places(device, &[&[sampler(&other)]]);
        assert_eq!(name.bytes().len(), 14 + 4 + 4 + 16);
        assert!(take_run_own(), "one not listed has this run's own");
        assert!(!take_run_own(), "taken");
        assert_eq!(name.bytes(), places(device, &[&[sampler(&other)]]).bytes());
        assert!(take_run_own());
        assert!(places(device, &[]).bytes().is_empty());
        assert!(places(device, &[&[]]).bytes().is_empty());
        assert!(!take_run_own());
        // Samplers made past the list leave the identity as it was.
        assert_eq!(identity(), b"title places");
    }
}
