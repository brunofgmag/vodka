//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use std::sync::OnceLock;

use larp_shader::emit::StaticSampler;
use windows::Win32::Graphics::Direct3D12::*;

/// The most anisotropy D3D12 takes.
const MOST_ANISOTROPY: u32 = 16;

/// Whether `LARP_ANISO_16` (`value`) is on: `1`, `on`, `true` or `yes`.
/// Unset or any other value leaves it off.
fn aniso_16_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// `LARP_ANISO_16`: the title's anisotropic samplers filter at 16x, the
/// most D3D12 takes, in place of the 2x to 8x the title asks for. Surfaces
/// seen at a grazing angle stay sharper. Off by default. It is read once per
/// run, so the static samplers made first (`pipeline::samplers::prime`), the
/// root signatures' and the samplers the title makes agree for the whole run.
/// After larpcity/larp #2910 (Jordanmuss99).
pub(crate) fn aniso_16() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = aniso_16_on(std::env::var("LARP_ANISO_16").ok().as_deref());
        if on {
            tracing::info!(
                "samplers: the title's anisotropic samplers filter at 16x (LARP_ANISO_16)"
            );
        }
        on
    })
}

/// Whether the D3D12 filter `filter` is anisotropic: plain, comparison,
/// minimum or maximum, with a point or a linear mip.
pub(crate) fn is_anisotropic(filter: u32) -> bool {
    filter & !0x181 == 0x54
}

/// The static sampler `s` as the host is given it: with `aniso_16`, an
/// anisotropic one filters at 16x.
pub(crate) fn static_sampler(s: &StaticSampler, aniso_16: bool) -> StaticSampler {
    let mut host = *s;
    if aniso_16 && is_anisotropic(s.filter) {
        host.max_anisotropy = MOST_ANISOTROPY;
    }
    host
}

/// A stage's static samplers as the host is given them ([`static_sampler`]
/// with [`aniso_16`]).
pub(crate) fn static_samplers(stage: &[StaticSampler]) -> Vec<StaticSampler> {
    let aniso_16 = aniso_16();
    stage.iter().map(|s| static_sampler(s, aniso_16)).collect()
}

enum MipBias {
    Auto,
    AutoSoft,
    Offset(f32),
    Off,
}

fn mip_bias_offset() -> f32 {
    static MODE: OnceLock<MipBias> = OnceLock::new();
    let mode = MODE.get_or_init(|| {
        let value = std::env::var("LARP_MIP_BIAS").unwrap_or_default();
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => MipBias::Auto,
            "auto-soft" => MipBias::AutoSoft,
            "off" => MipBias::Off,
            value => match value.parse::<f32>() {
                Ok(offset) if offset.is_finite() => MipBias::Offset(offset),
                _ => {
                    tracing::warn!(value, "sampler: invalid LARP_MIP_BIAS, using auto");
                    MipBias::Auto
                }
            },
        }
    });
    let Some(ratio) = crate::dlss::render_ratio() else { return 0.0 };
    match mode {
        MipBias::Auto => ratio.log2() - 1.0,
        MipBias::AutoSoft => ratio.log2(),
        MipBias::Offset(offset) => *offset,
        MipBias::Off => 0.0,
    }
}

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    fn host(&self, aniso_16: bool, mip_bias_offset: impl FnOnce() -> f32) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        let aniso = self.mag >= 2 || self.min >= 2;
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            0x55
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        let mut bias = self.bias;
        if reduction == 0
            && self.compare < LESS
            && self.mip != 0
            && self.min_lod < self.max_lod
            && (aniso || linear(self.min) != 0 || linear(self.mag) != 0)
        {
            let offset = mip_bias_offset();
            if offset != 0.0 {
                bias = (bias + offset).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX);
            }
        }
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(self.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(self.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(self.address[2] as i32),
            MipLODBias: bias,
            MaxAnisotropy: match (aniso, aniso_16) {
                (false, _) => 1,
                (true, true) => MOST_ANISOTROPY,
                (true, false) => self.anisotropy.clamp(1, MOST_ANISOTROPY),
            },
            ComparisonFunc: D3D12_COMPARISON_FUNC(self.compare.max(1) as i32),
            BorderColor: self.border,
            MinLOD: self.min_lod,
            // Without a mip filter the console samples mip 0 only.
            MaxLOD: if self.mip == 0 {
                self.min_lod
            } else {
                self.max_lod
            },
        }
    }
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
pub(crate) fn console(words: &[u32; 27]) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: f(11),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host(aniso_16(), mip_bias_offset)
}

#[cfg(test)]
mod tests {
    use larp_shader::emit::StaticSampler;

    use super::{Fields, aniso_16_on, is_anisotropic, static_sampler};

    #[test]
    fn bias_only_changes_mipmapped_texture_filters() {
        let linear = Fields {
            mag: 1,
            min: 1,
            mip: 2,
            mode: 0,
            address: [1; 3],
            anisotropy: 8,
            compare: 1,
            min_lod: 0.0,
            max_lod: 8.0,
            bias: 0.5,
            border: [0.0; 4],
        };
        let offset = || -1.5;
        assert_eq!(linear.host(false, offset).MipLODBias, -1.0);
        assert_eq!(
            Fields { min: 3, ..linear }.host(false, offset).MipLODBias,
            -1.0
        );
        for excluded in [
            Fields { compare: 2, ..linear },
            Fields { mode: 1, ..linear },
            Fields { mode: 2, ..linear },
            Fields { mip: 0, ..linear },
            Fields { max_lod: 0.0, ..linear },
            Fields { mag: 0, min: 0, ..linear },
        ] {
            assert_eq!(excluded.host(false, offset).MipLODBias, linear.bias);
        }
    }

    #[test]
    fn aniso_16_raises_only_the_anisotropic_samplers_the_title_makes() {
        let anisotropic = Fields {
            mag: 3,
            min: 3,
            mip: 2,
            mode: 0,
            address: [1; 3],
            anisotropy: 4,
            compare: 1,
            min_lod: 0.0,
            max_lod: 8.0,
            bias: 0.0,
            border: [0.0; 4],
        };
        let none = || 0.0;
        assert_eq!(anisotropic.host(false, none).MaxAnisotropy, 4);
        let raised = anisotropic.host(true, none);
        assert_eq!(raised.MaxAnisotropy, 16);
        assert!(is_anisotropic(raised.Filter.0 as u32));
        let linear = Fields {
            mag: 1,
            min: 1,
            ..anisotropic
        };
        let point = Fields {
            mag: 0,
            min: 0,
            ..anisotropic
        };
        for plain in [linear, point] {
            let host = plain.host(true, none);
            assert_eq!(host.MaxAnisotropy, 1);
            assert!(!is_anisotropic(host.Filter.0 as u32));
        }
    }

    #[test]
    fn aniso_16_raises_only_anisotropic_static_samplers() {
        let at = |filter| StaticSampler {
            filter,
            address: [1; 3],
            mip_lod_bias: 0.0,
            max_anisotropy: 4,
            comparison: 1,
            border: 0,
            min_lod: 0.0,
            max_lod: 12.0,
        };
        for filter in [0x54, 0x55, 0xd4, 0xd5, 0x154, 0x155, 0x1d4, 0x1d5] {
            let raised = static_sampler(&at(filter), true);
            assert_eq!(raised.max_anisotropy, 16, "{filter:#x}");
            let kept = static_sampler(&at(filter), false);
            assert_eq!(kept, at(filter), "{filter:#x}");
        }
        for filter in [0x0, 0x1, 0x14, 0x15, 0x94, 0x95, 0x115, 0x195] {
            assert_eq!(static_sampler(&at(filter), true), at(filter), "{filter:#x}");
        }
    }

    #[test]
    fn aniso_16_is_on_only_for_an_on_word() {
        for on in ["1", "on", "TRUE", " yes "] {
            assert!(aniso_16_on(Some(on)), "{on:?}");
        }
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("off"),
            Some("false"),
            Some("no"),
            Some("16"),
        ] {
            assert!(!aniso_16_on(off), "{off:?}");
        }
    }
}
