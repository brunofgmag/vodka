//! One mirror temporal resolve can receive a *typed null* weights CBV (#2696).
//! The zero page is a correct null binding, but zero spatial and base history
//! weights crush shadows in this pass. Keep the original PSO for live
//! views, including live buffers with zero-valued contents.

use std::sync::OnceLock;

const MIRROR_TAA: &str = "77f4be0b85760239";
pub(crate) const WEIGHTS_TABLE: u8 = 1;
pub(crate) const WEIGHTS_ENTRY: u32 = 6;
static CURRENT_PS: OnceLock<&'static [u8]> = OnceLock::new();

/// Installed by the executable before any pipeline work. This is a second
/// pixel shader, not a replacement for the translation in the disk cache.
pub fn install_mirror_resolve(code: &'static [u8]) {
    let _ = CURRENT_PS.set(code);
}

/// Only use our PS when its existing root signature exposes the current
/// light texture as t1, space2. In this program the centre RGB load and four
/// neighbour taps share table 1, entry 3. History and velocity are separate.
pub(super) fn bytecode(stage: &super::host::Stage) -> Option<&'static [u8]> {
    if stage.shader.stage != "pixel" || stage.shader.hash != MIRROR_TAA || stage.quad || stage.lean {
        return None;
    }
    let t = stage.translated();
    if t.replaced || !matches_layout(&t.host.promoted_cbvs, &t.host.promoted_table_srvs) {
        return None;
    }
    CURRENT_PS.get().copied()
}

fn matches_layout(cbvs: &[(u8, u8, u32)], textures: &[(u8, u8, u32, u8)]) -> bool {
    matches!(cbvs, [(128, WEIGHTS_TABLE, WEIGHTS_ENTRY)])
        && textures.contains(&(1, 1, 3, 2))
}

#[cfg(test)]
#[path = "../../tests/unit/mirror.rs"]
mod tests;
