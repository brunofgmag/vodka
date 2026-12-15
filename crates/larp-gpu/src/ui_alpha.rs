//! The interface's alpha for Streamline DLSS-G's interface recomposition
//! (`kBufferTypeUIAlpha` with `enableUserInterfaceRecomposition`), on with
//! `LARP_FG_UI_ALPHA=1`. A port of larp 020a1b317 to this layer's planes.
//!
//! With one plane the title lays its interface over its own back buffer,
//! so the picture DLSS-G gets as the one without the interface still has
//! it. The switch makes the title hand its interface over as a plane of its
//! own at a 4K output too (`larp_hle::settings`), as it already does at any
//! other output. The first plane is then the picture without the interface,
//! and [`record`] draws the interface plane's alpha into a one-channel
//! texture of ours at the window's size. With the frame without the
//! interface, the final frame and this alpha, DLSS-G moves the scene under
//! the interface and leaves the interface where the title drew it.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::transition;

/// The alpha's format: one channel, as `kBufferTypeUIAlpha` wants, with
/// eight bits (Streamline warns against two-bit alpha).
pub(crate) const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8_UNORM;

/// The state the alpha rests in between lists, which is the state it is
/// tagged in.
pub(crate) const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// Whether `LARP_FG_UI_ALPHA` asks for the interface's alpha: off when
/// unset, empty or an off word, on for anything else, as
/// `larp_core::switch::on` reads it in `larp_hle::settings`.
fn parse(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| !matches!(v.to_ascii_lowercase().as_str(), "" | "0" | "off" | "false" | "no"))
}

/// Whether DLSS-G gets the interface's alpha (`LARP_FG_UI_ALPHA=1`).
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse(std::env::var("LARP_FG_UI_ALPHA").ok().as_deref());
        if on {
            tracing::info!("Streamline: the interface's alpha goes to DLSS-G, with interface recomposition (LARP_FG_UI_ALPHA=1)");
        }
        on
    })
}

/// The `ui_buffer_format` DLSS-G's options name: the alpha's when it is
/// wanted, else 0.
pub(crate) fn format() -> u32 {
    if wanted() { FORMAT.0 as u32 } else { 0 }
}

/// The alpha texture and its size. One is enough: Streamline copies a tag
/// valid only now on the list that tags it, before a later list of ours
/// draws into it again.
static TEXTURE: Mutex<Option<(ID3D12Resource, [u32; 2])>> = Mutex::new(None);

/// The alpha texture at `size`, made or made again when the size changes.
fn texture(device: &ID3D12Device, size: [u32; 2]) -> Option<ID3D12Resource> {
    let mut kept = TEXTURE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((texture, at)) = kept.as_ref()
        && *at == size
    {
        return Some(texture.clone());
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: FORMAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain resource creation from live descriptions.
    let result = unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, REST, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(texture)) => {
            *kept = Some((texture.clone(), size));
            Some(texture)
        }
        (result, _) => {
            tracing::warn!(?result, ?size, "Streamline: no texture for the interface's alpha, DLSS-G gets none");
            None
        }
    }
}

/// Records on `list`, a list of the layer's own, the alpha of the
/// interface plane `plane` (viewed as `viewed`) drawn over all of a texture
/// of ours at `size`, and returns that texture, in [`REST`]. `plane` must
/// be readable by pixel shaders. The draw sets the list's descriptor heap,
/// root signature, pipeline, target, viewport, scissor and topology and
/// puts none of them back.
pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    plane: &ID3D12Resource,
    viewed: DXGI_FORMAT,
    size: [u32; 2],
) -> Option<ID3D12Resource> {
    let texture = texture(&host.device, size)?;
    // SAFETY: an open list of ours; the texture is ours and live.
    unsafe { list.ResourceBarrier(&[transition(&texture, REST, D3D12_RESOURCE_STATE_RENDER_TARGET)]) };
    let drawn = crate::planes::record_alpha(host, list, &texture, size, plane, viewed);
    // SAFETY: as above.
    unsafe { list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_RENDER_TARGET, REST)]) };
    drawn.then_some(texture)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn the_interface_alpha_is_off_unless_asked() {
        for off in [None, Some(""), Some("0"), Some("off"), Some(" no "), Some("FALSE")] {
            assert!(!parse(off), "{off:?}");
        }
        for on in [Some("1"), Some(" ON "), Some("true"), Some("yes"), Some("maybe")] {
            assert!(parse(on), "{on:?}");
        }
    }
}
