use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use windows::Win32::Graphics::Direct3D12::{D3D12_PLACED_SUBRESOURCE_FOOTPRINT, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::*;

const PRESENT_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct PhotoFrame {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) hdr_paper_white: Option<f32>,
}

struct PhotoRequests {
    pending: AtomicBool,
    next: AtomicU64,
    slot: Mutex<Option<(u64, Sender<PhotoFrame>)>>,
}

impl PhotoRequests {
    const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            next: AtomicU64::new(0),
            slot: Mutex::new(None),
        }
    }

    fn request(&self) -> Result<(u64, Receiver<PhotoFrame>)> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(slot.is_none(), "a photo is already waiting for a frame");
        let id = self.next.fetch_add(1, Relaxed);
        let (send, receive) = mpsc::channel();
        *slot = Some((id, send));
        self.pending.store(true, Relaxed);
        Ok((id, receive))
    }

    fn take(&self) -> Option<Sender<PhotoFrame>> {
        if !self.pending.load(Relaxed) {
            return None;
        }
        self.clear_if(|_| true)
    }

    fn clear_if(&self, matches: impl FnOnce(u64) -> bool) -> Option<Sender<PhotoFrame>> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|(id, _)| matches(*id)) {
            self.pending.store(false, Relaxed);
            return slot.take().map(|(_, sender)| sender);
        }
        None
    }
}

static PHOTOS: PhotoRequests = PhotoRequests::new();

pub(crate) fn claim_pending() -> Option<Sender<PhotoFrame>> {
    PHOTOS.take()
}

pub fn capture_png() -> Result<(u64, Vec<u8>)> {
    let (id, receive) = PHOTOS.request()?;
    let photo = match receive.recv_timeout(PRESENT_TIMEOUT) {
        Ok(photo) => photo,
        Err(RecvTimeoutError::Disconnected) => bail!("could not read back the presented frame"),
        Err(RecvTimeoutError::Timeout) => {
            drop(PHOTOS.clear_if(|pending_id| pending_id == id));
            bail!(
                "no photo frame read back within {} seconds",
                PRESENT_TIMEOUT.as_secs()
            );
        }
    };
    Ok((id, photo.rows()?.encode()?))
}

impl PhotoFrame {
    fn rows(&self) -> Result<super::PngRows> {
        let format = self.footprint.Footprint.Format;
        let pixel_size = match format {
            DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            | DXGI_FORMAT_B8G8R8A8_UNORM
            | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            | DXGI_FORMAT_R10G10B10A2_UNORM => 4,
            DXGI_FORMAT_R16G16B16A16_FLOAT => 8,
            _ => bail!("unsupported screenshot format {}", format.0),
        };
        let pq = self.hdr_paper_white.map(pq_table);
        super::with_read_back(
            &self.buffer,
            &self.footprint,
            pixel_size,
            |width, height, pitch, rows| {
                super::png_rows(width, height, pitch, rows, 1, pixel_size, |p| {
                    photo_pixel(format, p, pq.as_ref())
                })
            },
        )
    }
}

fn photo_pixel(format: DXGI_FORMAT, p: &[u8], pq: Option<&[f32; 1024]>) -> [u8; 3] {
    match format {
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let word = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let rgb = [word & 1023, (word >> 10) & 1023, (word >> 20) & 1023];
            if let Some(pq) = pq {
                return hdr_to_sdr(rgb.map(|code| pq[code as usize]));
            }
            rgb.map(|code| ((code * 255 + 511) / 1023) as u8)
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => [0, 2, 4].map(|i| {
            quantize(crate::primitive::half_to_f32(u16::from_le_bytes([
                p[i],
                p[i + 1],
            ])))
        }),
        _ => super::rgb8(
            p,
            matches!(
                format,
                DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            ),
        ),
    }
}

fn pq_table(paper_white: f32) -> [f32; 1024] {
    std::array::from_fn(|i| {
        let p = (i as f32 / 1023.0).powf(1.0 / 78.84375);
        ((p - 0.8359375).max(0.0) / (18.851_563 - 18.6875 * p)).powf(1.0 / 0.1593017578125)
            * (10_000.0 / paper_white)
    })
}

fn hdr_to_sdr([r, g, b]: [f32; 3]) -> [u8; 3] {
    let rgb = [
        1.660_491 * r - 0.587_641 * g - 0.072_850 * b,
        -0.124_550 * r + 1.132_900 * g - 0.008_349 * b,
        -0.018_151 * r - 0.100_579 * g + 1.118_730 * b,
    ];
    let peak = rgb[0].max(rgb[1]).max(rgb[2]);
    const KNEE: f32 = 0.75;
    let scale = if peak > KNEE {
        (1.0 - (1.0 - KNEE).powi(2) / (peak + 1.0 - 2.0 * KNEE)) / peak
    } else {
        1.0
    };
    rgb.map(|c| {
        let linear = (c * scale).clamp(0.0, 1.0);
        quantize(if linear <= 0.003_130_8 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        })
    })
}

fn quantize(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_png_preserves_full_size_and_ignores_row_padding() {
        let pixels = [
            0, 0, 255, 0, 0, 255, 0, 1, 255, 0, 0, 2, 99, 99, 99, 99, 30, 20, 10, 3, 60, 50, 40, 4,
            90, 80, 70, 5,
        ];
        let pack = |data| {
            super::super::png_rows(3, 2, 16, data, 1, 4, |p| {
                photo_pixel(DXGI_FORMAT_B8G8R8A8_UNORM, p, None)
            })
        };
        let png = pack(&pixels).unwrap().encode().unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..29], b"IHDR\0\0\0\x03\0\0\0\x02\x08\x02\0\0\0");
        assert_eq!(&png[37..41], b"IDAT");
        let size = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        let mut output = [0; 20];
        let (rgb, rc) =
            zlib_rs::decompress_slice(&mut output, &png[41..41 + size], Default::default());
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        assert_eq!(
            rgb,
            &[
                0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 10, 20, 30, 40, 50, 60, 70, 80, 90
            ]
        );
        assert!(pack(&pixels[..27]).is_err());
    }

    #[test]
    fn screenshot_rows_keep_diagnostic_half_size_sampling() {
        let mut pixels = Vec::new();
        for y in 0..5 {
            for x in 0..5 {
                pixels.extend([x, y, x + y, 255]);
            }
            pixels.extend([99; 4]);
        }
        let rows = super::super::png_rows(5, 5, 24, &pixels, 2, 4, |p| {
            photo_pixel(DXGI_FORMAT_R8G8B8A8_UNORM, p, None)
        })
        .unwrap();
        assert_eq!((rows.width, rows.height), (2, 2));
        assert_eq!(rows.raw, [0, 0, 0, 0, 2, 0, 2, 0, 0, 2, 2, 2, 2, 4]);
    }

    #[test]
    fn screenshot_pixel_decodes_sdr_and_hdr_ranges() {
        let rgb10 = (1023_u32 | 512 << 10 | 3 << 30).to_le_bytes();
        assert_eq!(
            photo_pixel(DXGI_FORMAT_R10G10B10A2_UNORM, &rgb10, None),
            [255, 128, 0]
        );
        let half = [0, 0x3c, 0, 0x38, 0, 0, 0, 0x3c];
        assert_eq!(
            photo_pixel(DXGI_FORMAT_R16G16B16A16_FLOAT, &half, None),
            [255, 128, 0]
        );
        let pq = pq_table(100.0);
        // ST 2084 code 520 = 100 nits 1023 = 10,000 nits.
        assert!((0.99..1.02).contains(&pq[520]));
        assert!((99.99..100.01).contains(&pq[1023]));
        assert_eq!(hdr_to_sdr([pq[0]; 3]), [0; 3]);
        assert_eq!(hdr_to_sdr([pq[520]; 3]), [241; 3]);
    }

    #[test]
    fn screenshot_request_is_taken_once_and_old_timeout_cannot_cancel_a_retry() {
        let requests = PhotoRequests::new();
        let (old_id, old_receiver) = requests.request().unwrap();
        assert!(requests.request().is_err());
        let old_sender = requests.take().expect("present claims the pending request");
        assert!(requests.take().is_none());
        drop(old_sender);
        assert!(matches!(
            old_receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));

        let (new_id, new_receiver) = requests.request().unwrap();
        assert!(requests.clear_if(|id| id == old_id).is_none());
        assert!(matches!(
            new_receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        drop(
            requests
                .clear_if(|id| id == new_id)
                .expect("timeout removes its own request"),
        );
        assert!(matches!(
            new_receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(requests.take().is_none());
    }
}
