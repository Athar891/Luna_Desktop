use super::VisionError;
use crate::capture::{CapturedFrame, PixelFormat};
use image::imageops::FilterType;
use std::sync::Arc;

/// The only format `PreparedVisionImage` produces today. A free-form MIME string was
/// deliberately not used — there is exactly one supported output format in this phase, and an
/// enum with one variant still documents the contract precisely without inviting an
/// unvalidated string to be passed around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisionImageMimeType {
    Jpeg,
}

/// An encoded, bounded image ready to hand to a `VisionProvider`.
///
/// `bytes` are **raw JPEG bytes**, never Base64 — a provider adapter that needs Base64 for a
/// specific transport (e.g. embedding in a JSON request body) encodes it itself, at the
/// provider boundary; this generic, provider-independent type stays binary.
#[derive(Debug, Clone)]
pub struct PreparedVisionImage {
    pub mime_type: VisionImageMimeType,
    pub width: u32,
    pub height: u32,
    pub bytes: Arc<Vec<u8>>,
}

/// Bounds and quality for on-demand image preparation. Deliberately minimal — no AI/provider
/// settings belong here.
#[derive(Debug, Clone, Copy)]
pub struct VisionImageConfig {
    pub max_width: u32,
    pub max_height: u32,
    pub jpeg_quality: u8,
}

impl VisionImageConfig {
    pub const DEFAULT_MAX_WIDTH: u32 = 1280;
    pub const DEFAULT_MAX_HEIGHT: u32 = 1280;
    /// A mid-high JPEG quality — the purpose is UI legibility (readable text/icons) for a
    /// future multimodal model, not photographic/archival fidelity, so this doesn't need to be
    /// close to 100.
    pub const DEFAULT_JPEG_QUALITY: u8 = 80;

    pub fn new(max_width: u32, max_height: u32, jpeg_quality: u8) -> Result<Self, VisionError> {
        if max_width == 0 {
            return Err(VisionError::InvalidConfig("max_width must be > 0".into()));
        }
        if max_height == 0 {
            return Err(VisionError::InvalidConfig("max_height must be > 0".into()));
        }
        if jpeg_quality == 0 || jpeg_quality > 100 {
            return Err(VisionError::InvalidConfig(format!("jpeg_quality must be in 1..=100, got {jpeg_quality}")));
        }
        Ok(Self { max_width, max_height, jpeg_quality })
    }
}

impl Default for VisionImageConfig {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_WIDTH, Self::DEFAULT_MAX_HEIGHT, Self::DEFAULT_JPEG_QUALITY).expect("default VisionImageConfig must be valid")
    }
}

/// Computes aspect-ratio-preserving output dimensions bounded by `(max_width, max_height)`,
/// never upscaling. Pure integer arithmetic (via `u64` intermediates to avoid overflow on the
/// cross-multiplication) — no floating point, so the result is exact and reproducible.
pub fn calculate_target_dimensions(source_width: u32, source_height: u32, max_width: u32, max_height: u32) -> Result<(u32, u32), VisionError> {
    if source_width == 0 || source_height == 0 {
        return Err(VisionError::InvalidFrame("source dimensions must be non-zero".into()));
    }
    if source_width <= max_width && source_height <= max_height {
        return Ok((source_width, source_height));
    }

    // Scale to fit max_width first; if the resulting height still exceeds max_height, scale to
    // fit max_height instead — whichever dimension is the binding constraint wins, and the
    // other is derived from it, which is what keeps the aspect ratio exact.
    let width_constrained_height = (max_width as u64 * source_height as u64) / source_width as u64;
    let (target_w, target_h) = if width_constrained_height <= max_height as u64 {
        (max_width, width_constrained_height as u32)
    } else {
        let height_constrained_width = (max_height as u64 * source_width as u64) / source_height as u64;
        (height_constrained_width as u32, max_height)
    };

    // Integer division can round a very extreme aspect ratio down to 0 in the non-binding
    // dimension — never hand back a zero-sized target.
    Ok((target_w.max(1), target_h.max(1)))
}

/// Reads `frame`'s native RGBA/BGRA pixels directly (respecting `bytes_per_row`, never assuming
/// tightly-packed rows) into a tightly-packed RGB buffer, dropping alpha (JPEG has no alpha
/// channel) — this is the one full-frame conversion pass this phase performs, acceptable here
/// specifically because image preparation is on-demand, not run at Phase 3's 2 FPS (see report
/// §12/§29).
fn to_rgb_buffer(frame: &CapturedFrame) -> Result<image::RgbImage, VisionError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(VisionError::InvalidFrame("frame has zero width or height".into()));
    }

    let bytes_per_pixel = frame.pixel_format.bytes_per_pixel();
    let (r_off, g_off, b_off) = match frame.pixel_format {
        PixelFormat::Rgba8 => (0usize, 1usize, 2usize),
        PixelFormat::Bgra8 => (2usize, 1usize, 0usize),
    };

    let width = frame.width as usize;
    let height = frame.height as usize;
    let mut out = vec![0u8; width.checked_mul(height).and_then(|n| n.checked_mul(3)).ok_or_else(|| VisionError::InvalidFrame("frame dimensions overflowed".into()))?];

    for y in 0..height {
        let row_start = y.checked_mul(frame.bytes_per_row).ok_or_else(|| VisionError::InvalidFrame("row offset overflowed".into()))?;
        for x in 0..width {
            let pixel_offset = x.checked_mul(bytes_per_pixel).ok_or_else(|| VisionError::InvalidFrame("pixel offset overflowed".into()))?;
            let pixel_start = row_start.checked_add(pixel_offset).ok_or_else(|| VisionError::InvalidFrame("pixel start overflowed".into()))?;
            let pixel_end = pixel_start.checked_add(bytes_per_pixel).ok_or_else(|| VisionError::InvalidFrame("pixel end overflowed".into()))?;
            let pixel = frame.data.get(pixel_start..pixel_end).ok_or_else(|| {
                VisionError::InvalidFrame(format!("frame buffer too small for pixel at ({x}, {y}): need bytes [{pixel_start}..{pixel_end}), have {}", frame.data.len()))
            })?;

            let out_idx = (y * width + x) * 3;
            out[out_idx] = pixel[r_off];
            out[out_idx + 1] = pixel[g_off];
            out[out_idx + 2] = pixel[b_off];
        }
    }

    image::RgbImage::from_raw(frame.width, frame.height, out).ok_or_else(|| VisionError::ImagePreparation("failed to construct RGB image buffer".into()))
}

/// Resizes `rgb` down to `config`'s bounds if needed, using `FilterType::Triangle` — a linear
/// (bilinear-equivalent) filter. Evaluated against the alternatives: `Nearest` is cheaper but
/// produces visibly aliased/jagged UI edges and text at typical downscale ratios (e.g. Retina
/// 3024px → 1280px is more than 2x); `Lanczos3`/`CatmullRom`/`Gaussian` produce a sharper or
/// smoother result but cost meaningfully more CPU per pixel for output this phase only needs to
/// be *legible* to a future model, not archival-quality. Triangle is the documented "balanced"
/// choice in the `image` crate's own filter guidance and is what this phase uses. If the target
/// size already equals the source size, no resize call is made at all — the original buffer is
/// returned as-is (no redundant copy for the common "frame is already small" case, e.g. a
/// non-Retina external display or the brief's own 800×600 example).
fn resize_if_needed(rgb: image::RgbImage, config: &VisionImageConfig) -> Result<image::RgbImage, VisionError> {
    let (target_w, target_h) = calculate_target_dimensions(rgb.width(), rgb.height(), config.max_width, config.max_height)?;
    if target_w == rgb.width() && target_h == rgb.height() {
        Ok(rgb)
    } else {
        Ok(image::imageops::resize(&rgb, target_w, target_h, FilterType::Triangle))
    }
}

fn encode_jpeg(rgb: &image::RgbImage, quality: u8) -> Result<Vec<u8>, VisionError> {
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    encoder.encode_image(rgb).map_err(|e| VisionError::ImageEncoding(e.to_string()))?;
    Ok(buf)
}

/// The full on-demand preparation pipeline: `CapturedFrame` → RGB (alpha dropped) → resize if
/// needed → JPEG encode → `PreparedVisionImage`. This function is only ever called from
/// `VisionPipeline::analyze` — see the report §12 for the explicit confirmation that neither
/// `capture` nor `screen_state` calls this or anything like it.
pub fn prepare_image(frame: &CapturedFrame, config: &VisionImageConfig) -> Result<PreparedVisionImage, VisionError> {
    let rgb = to_rgb_buffer(frame)?;
    let rgb = resize_if_needed(rgb, config)?;
    let width = rgb.width();
    let height = rgb.height();
    let bytes = encode_jpeg(&rgb, config.jpeg_quality)?;
    Ok(PreparedVisionImage { mime_type: VisionImageMimeType::Jpeg, width, height, bytes: Arc::new(bytes) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CaptureSource;
    use std::time::Instant;

    fn solid_rgba_frame(width: u32, height: u32, r: u8, g: u8, b: u8) -> CapturedFrame {
        let bytes_per_row = width as usize * 4;
        let mut data = vec![0u8; height as usize * bytes_per_row];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&[r, g, b, 255]);
        }
        CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(data),
            source: CaptureSource::Display { display_id: 1 },
        }
    }

    // ---- Tests 1-5: VisionImageConfig validation ----

    #[test]
    fn default_image_config_is_valid() {
        let _ = VisionImageConfig::default();
    }

    #[test]
    fn zero_max_width_is_rejected() {
        assert!(matches!(VisionImageConfig::new(0, 1280, 80), Err(VisionError::InvalidConfig(_))));
    }

    #[test]
    fn zero_max_height_is_rejected() {
        assert!(matches!(VisionImageConfig::new(1280, 0, 80), Err(VisionError::InvalidConfig(_))));
    }

    #[test]
    fn jpeg_quality_zero_is_rejected() {
        assert!(matches!(VisionImageConfig::new(1280, 1280, 0), Err(VisionError::InvalidConfig(_))));
    }

    #[test]
    fn jpeg_quality_above_100_is_rejected() {
        assert!(matches!(VisionImageConfig::new(1280, 1280, 101), Err(VisionError::InvalidConfig(_))));
    }

    // ---- Tests 6-8: target dimension calculation ----

    #[test]
    fn small_image_is_not_upscaled() {
        assert_eq!(calculate_target_dimensions(800, 600, 1280, 1280).unwrap(), (800, 600));
    }

    #[test]
    fn wide_image_preserves_aspect_ratio() {
        assert_eq!(calculate_target_dimensions(3024, 1964, 1280, 1280).unwrap(), (1280, 831));
    }

    #[test]
    fn tall_image_preserves_aspect_ratio() {
        assert_eq!(calculate_target_dimensions(1000, 2000, 1280, 1280).unwrap(), (640, 1280));
    }

    // ---- Tests 9-11: pixel conversion ----

    #[test]
    fn rgba_frame_converts_correctly() {
        let frame = solid_rgba_frame(16, 16, 200, 60, 40);
        let config = VisionImageConfig::new(64, 64, 90).unwrap();
        let prepared = prepare_image(&frame, &config).unwrap();

        let decoded = image::load_from_memory(&prepared.bytes).unwrap().to_rgb8();
        let px = decoded.get_pixel(8, 8);
        // JPEG is lossy — allow a generous tolerance rather than an exact match.
        assert!((px[0] as i32 - 200).abs() < 12, "R={}", px[0]);
        assert!((px[1] as i32 - 60).abs() < 12, "G={}", px[1]);
        assert!((px[2] as i32 - 40).abs() < 12, "B={}", px[2]);
    }

    #[test]
    fn bgra_frame_converts_correctly_and_matches_rgba_equivalent() {
        let width = 16u32;
        let height = 16u32;
        let bytes_per_row = width as usize * 4;
        // Same visual pixel (R=200,G=60,B=40), byte order swapped: B,G,R,A.
        let mut data = vec![0u8; height as usize * bytes_per_row];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&[40, 60, 200, 255]);
        }
        let bgra_frame = CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Bgra8,
            data: Arc::new(data),
            source: CaptureSource::Display { display_id: 1 },
        };
        let config = VisionImageConfig::new(64, 64, 90).unwrap();
        let prepared = prepare_image(&bgra_frame, &config).unwrap();
        let decoded = image::load_from_memory(&prepared.bytes).unwrap().to_rgb8();
        let px = decoded.get_pixel(8, 8);
        assert!((px[0] as i32 - 200).abs() < 12, "R={}", px[0]);
        assert!((px[1] as i32 - 60).abs() < 12, "G={}", px[1]);
        assert!((px[2] as i32 - 40).abs() < 12, "B={}", px[2]);
    }

    #[test]
    fn row_padding_is_respected() {
        let width = 4u32;
        let height = 2u32;
        let tight_row = width as usize * 4;
        let padded_bytes_per_row = tight_row + 32;
        let mut data = vec![0u8; height as usize * padded_bytes_per_row];
        // Row 0: solid (10,10,10). Row 1 (at the *padded* offset): solid (220,30,30).
        for x in 0..width as usize {
            data[x * 4..x * 4 + 4].copy_from_slice(&[10, 10, 10, 255]);
        }
        let row1_start = padded_bytes_per_row;
        for x in 0..width as usize {
            data[row1_start + x * 4..row1_start + x * 4 + 4].copy_from_slice(&[220, 30, 30, 255]);
        }
        let frame = CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row: padded_bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(data),
            source: CaptureSource::Display { display_id: 1 },
        };
        let config = VisionImageConfig::new(64, 64, 90).unwrap();
        let prepared = prepare_image(&frame, &config).unwrap();
        let decoded = image::load_from_memory(&prepared.bytes).unwrap().to_rgb8();

        let row0_px = decoded.get_pixel(1, 0);
        let row1_px = decoded.get_pixel(1, 1);
        assert!(row0_px[0] < 40, "row 0 must read the dark pixel, got {row0_px:?}");
        assert!(row1_px[0] > 180, "row 1 must be read from bytes_per_row, not width*bytes_per_pixel, got {row1_px:?}");
    }

    // ---- Test 12: malformed frame rejected without panic ----

    #[test]
    fn malformed_frame_is_rejected_without_panic() {
        let frame = CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width: 500,
            height: 500,
            bytes_per_row: 2000,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(vec![0u8; 8]), // wildly too small
            source: CaptureSource::Display { display_id: 1 },
        };
        let config = VisionImageConfig::default();
        assert!(matches!(prepare_image(&frame, &config), Err(VisionError::InvalidFrame(_))));
    }

    // ---- Tests 13-14: JPEG validity ----

    #[test]
    fn prepared_output_is_valid_jpeg() {
        let frame = solid_rgba_frame(32, 32, 128, 128, 128);
        let config = VisionImageConfig::default();
        let prepared = prepare_image(&frame, &config).unwrap();
        assert_eq!(prepared.bytes[0..2], [0xFF, 0xD8], "JPEG SOI marker");
        assert!(image::load_from_memory(&prepared.bytes).is_ok());
    }

    #[test]
    fn prepared_metadata_matches_decoded_dimensions() {
        let frame = solid_rgba_frame(3024, 1964, 90, 90, 90);
        let config = VisionImageConfig::default();
        let prepared = prepare_image(&frame, &config).unwrap();
        let decoded = image::load_from_memory(&prepared.bytes).unwrap();
        assert_eq!(prepared.width, decoded.width());
        assert_eq!(prepared.height, decoded.height());
        assert_eq!((prepared.width, prepared.height), (1280, 831));
    }

    // ---- Test 15: JPEG quality reaches the encoder ----

    #[test]
    fn jpeg_quality_from_config_reaches_the_encoder() {
        // A busy/noisy source compresses very differently at different qualities; a flat solid
        // color can compress identically regardless of quality, so use varied pixel content
        // rather than asserting a specific size relationship (which would be fragile).
        let width = 64u32;
        let height = 64u32;
        let bytes_per_row = width as usize * 4;
        let mut data = vec![0u8; height as usize * bytes_per_row];
        for (i, px) in data.chunks_exact_mut(4).enumerate() {
            let v = ((i * 37) % 256) as u8;
            px.copy_from_slice(&[v, 255u8.wrapping_sub(v), (v / 2), 255]);
        }
        let frame = CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(data),
            source: CaptureSource::Display { display_id: 1 },
        };

        let low = prepare_image(&frame, &VisionImageConfig::new(64, 64, 5).unwrap()).unwrap();
        let high = prepare_image(&frame, &VisionImageConfig::new(64, 64, 95).unwrap()).unwrap();
        assert_ne!(*low.bytes, *high.bytes, "different jpeg_quality values must actually change the encoder's output");
    }
}
