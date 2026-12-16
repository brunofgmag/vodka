//! The settings menu's controller picture follows the pad: the title draws
//! it from one loose texture file, `data\ttdb\ui\platform.ttpf` (an Xbox
//! Series pad). With a PlayStation pad connected, an open of that file is
//! answered with `platform.ttpf.dualsense` beside it (the PS5 build's
//! DualSense picture, in the same layout) when that file is there; without
//! one, with the title's own file. Every open of it is decided anew, so the
//! picture follows a pad plugged in or unplugged the next time the title
//! reads the file.
//!
//! The DualSense file is not part of larp and nothing makes it: a user puts
//! it there. Without it the title's own picture is shown with every pad, and
//! the log says once that the file is missing.

/// What an open of `path` (no NUL) is answered with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Picture {
    /// Not the controller picture's file: opened as asked.
    Other,
    /// The title's own picture (no PlayStation pad).
    Title,
    /// The DualSense picture: this path instead, ending with a NUL.
    DualSense(Vec<u16>),
    /// A PlayStation pad, but no DualSense file beside the title's: the
    /// title's own picture.
    NoDualSenseFile,
}

/// The picture to answer an open of `path` (no NUL) with: the DualSense
/// picture beside the controller picture's file while `playstation_pad`,
/// when `exists` finds it.
pub(crate) fn choose(
    path: &[u16],
    playstation_pad: bool,
    exists: impl Fn(&[u16]) -> bool,
) -> Picture {
    if !is_picture(path) {
        return Picture::Other;
    }
    if !playstation_pad {
        return Picture::Title;
    }
    let mut variant = path.to_vec();
    variant.extend(DUALSENSE.encode_utf16());
    if exists(&variant) {
        variant.push(0);
        Picture::DualSense(variant)
    } else {
        Picture::NoDualSenseFile
    }
}

/// What is added to the picture file's name for the DualSense picture.
const DUALSENSE: &str = ".dualsense";

/// Whether `path` names the controller picture's file: it ends with
/// `ttdb\ui\platform.ttpf`, whatever the case or the separators.
fn is_picture(path: &[u16]) -> bool {
    const PICTURE: [&str; 3] = ["ttdb", "ui", "platform.ttpf"];
    let mut parts = path
        .split(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
        .rev();
    PICTURE.iter().rev().all(|want| {
        parts.next().is_some_and(|part| {
            part.len() == want.len()
                && part
                    .iter()
                    .zip(want.bytes())
                    .all(|(&c, w)| u8::try_from(c).is_ok_and(|c| c.eq_ignore_ascii_case(&w)))
        })
    })
}

/// [`choose`] for a path the title opens, with the pads open now and the
/// file system: the path to open instead, if any. Logged; a missing
/// DualSense file is told once.
pub(crate) fn redirect(path: &[u16]) -> Option<Vec<u16>> {
    if !is_picture(path) {
        return None;
    }
    let pad = crate::modules::gameinput::playstation_pad_open();
    let picture = choose(path, pad, |p| {
        std::path::Path::new(&String::from_utf16_lossy(p)).is_file()
    });
    tracing::info!(
        playstation_pad = pad,
        picture = match picture {
            Picture::DualSense(_) => "DualSense",
            _ => "the title's",
        },
        "pad picture: the title reads the settings menu's controller picture"
    );
    match picture {
        Picture::DualSense(variant) => Some(variant),
        Picture::NoDualSenseFile => {
            static TOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !TOLD.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!(
                    file = format!("{}{DUALSENSE}", String::from_utf16_lossy(path)),
                    "pad picture: no DualSense picture there; the title's own picture is shown with a PlayStation pad too"
                );
            }
            None
        }
        Picture::Other | Picture::Title => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Picture, choose};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    const GAME: &str = r"D:\Games\Title\data\ttdb\ui\platform.ttpf";

    #[test]
    fn a_playstation_pad_gets_the_dualsense_picture() {
        let got = choose(&w(GAME), true, |p| {
            String::from_utf16_lossy(p) == format!("{GAME}.dualsense")
        });
        let mut want = w(&format!("{GAME}.dualsense"));
        want.push(0);
        assert_eq!(got, Picture::DualSense(want));
    }

    #[test]
    fn no_playstation_pad_keeps_the_title_s_picture() {
        assert_eq!(choose(&w(GAME), false, |_| true), Picture::Title);
    }

    #[test]
    fn no_dualsense_file_keeps_the_title_s_picture() {
        // The DualSense file is the user's to put there: without it, the
        // title's picture, and nothing else is tried.
        assert_eq!(choose(&w(GAME), true, |_| false), Picture::NoDualSenseFile);
    }

    #[test]
    fn the_name_is_matched_whatever_its_case_and_separators() {
        let path = w(r"\?\d:/game/DATA/TTDB/UI/Platform.TTPF");
        assert!(matches!(
            choose(&path, true, |_| true),
            Picture::DualSense(_)
        ));
    }

    #[test]
    fn other_files_are_left_alone_and_never_looked_for() {
        for other in [
            r"D:\Game\data\ttdb\ui\ttdb_ui.ttpf",
            r"D:\Game\data\ttdb\ui\platform.ttpf.dualsense",
            r"D:\Game\data\ttdb\other\platform.ttpf",
            "",
        ] {
            let got = choose(&w(other), true, |_| panic!("looked for {other}"));
            assert_eq!(got, Picture::Other, "{other}");
        }
    }
}
