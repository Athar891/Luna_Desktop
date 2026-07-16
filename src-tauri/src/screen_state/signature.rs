use super::{ScreenStateConfig, ScreenStateError};
use crate::capture::{CapturedFrame, PixelFormat};

/// A compact, fixed-size grayscale summary of a captured frame — small enough to compare two
/// visual states cheaply (a few thousand bytes for the 64x64 default) instead of comparing
/// full-resolution pixel buffers (potentially tens of megabytes at Retina resolution) on every
/// capture tick. See the Phase 3 report §8 for the memory-ownership rationale.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameSignature {
    pub source_sequence: u64,
    pub width: u32,
    pub height: u32,
    /// One grayscale intensity (`0..=255`) per signature cell, row-major. `Box<[u8]>`, not
    /// `Vec<f64>`: a grayscale intensity naturally fits `u8`, and a boxed slice is a single
    /// allocation with no spare capacity, appropriate for a value that's built once and never
    /// grown/shrunk afterward.
    pub grayscale: Box<[u8]>,
}

/// Downsamples `frame` directly from its native pixel buffer into a small grayscale
/// `FrameSignature`, without ever constructing an intermediate full- or reduced-resolution
/// `image` crate buffer.
///
/// **Image crate decision** (Phase 3 report §27): `image::imageops::resize` was evaluated and
/// rejected for this path — it would require first wrapping `CapturedFrame.data` in an
/// `image::ImageBuffer` (a real, if cheap, additional structure), then running a generic
/// resampling filter designed for *display-quality* output (even "nearest" still walks the
/// crate's generic resize machinery), for a result this code immediately discards down to raw
/// `u8` intensities anyway. Direct sampling straight out of `CapturedFrame.data` — computing
/// the exact byte offset for each of the (`signature_width` × `signature_height`) sample
/// points, per this function's loop below — needs no intermediate image type and does the same
/// amount of real work with less machinery, which fits a "low CPU/memory pressure" 2 FPS
/// detector better than routing through a general-purpose image-resizing dependency.
pub fn generate_signature(frame: &CapturedFrame, config: &ScreenStateConfig) -> Result<FrameSignature, ScreenStateError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(ScreenStateError::InvalidFrame("frame has zero width or height".into()));
    }

    let bytes_per_pixel = frame.pixel_format.bytes_per_pixel();
    // Channel offsets within each pixel — BGRA is handled by re-indexing which byte is which
    // channel, never by assuming RGBA order and silently reading the wrong channels.
    let (r_off, g_off, b_off) = match frame.pixel_format {
        PixelFormat::Rgba8 => (0usize, 1usize, 2usize),
        PixelFormat::Bgra8 => (2usize, 1usize, 0usize),
    };

    let sig_w = config.signature_width;
    let sig_h = config.signature_height;
    let mut grayscale = vec![0u8; (sig_w as usize) * (sig_h as usize)].into_boxed_slice();

    for sy in 0..sig_h {
        // Center-of-region sampling: picks the source row/column nearest the middle of each
        // signature cell's corresponding region, rather than always the region's first
        // row/column — reduces edge bias versus naive nearest-neighbor-from-origin sampling,
        // at the same O(1)-per-cell cost (no averaging, no intermediate buffer).
        let src_y = center_sample_index(sy, sig_h, frame.height);
        for sx in 0..sig_w {
            let src_x = center_sample_index(sx, sig_w, frame.width);

            // Real bytes_per_row is respected explicitly — row_start = src_y * bytes_per_row,
            // never assumed to equal width * bytes_per_pixel (a frame can have row padding).
            let row_start = (src_y as usize)
                .checked_mul(frame.bytes_per_row)
                .ok_or_else(|| ScreenStateError::InvalidFrame("row offset overflowed".into()))?;
            let pixel_offset =
                (src_x as usize).checked_mul(bytes_per_pixel).ok_or_else(|| ScreenStateError::InvalidFrame("pixel offset overflowed".into()))?;
            let pixel_start = row_start.checked_add(pixel_offset).ok_or_else(|| ScreenStateError::InvalidFrame("pixel start overflowed".into()))?;
            let pixel_end = pixel_start.checked_add(bytes_per_pixel).ok_or_else(|| ScreenStateError::InvalidFrame("pixel end overflowed".into()))?;
            let pixel = frame.data.get(pixel_start..pixel_end).ok_or_else(|| {
                ScreenStateError::InvalidFrame(format!(
                    "frame buffer too small for sampled pixel at ({src_x}, {src_y}): need bytes [{pixel_start}..{pixel_end}), have {}",
                    frame.data.len()
                ))
            })?;

            let r = pixel[r_off] as u32;
            let g = pixel[g_off] as u32;
            let b = pixel[b_off] as u32;
            // Integer approximation of Y = 0.299R + 0.587G + 0.114B (77/256≈0.301,
            // 150/256≈0.586, 29/256≈0.113; 77+150+29=256, so a solid RGBA(v,v,v,v) pixel maps
            // to exactly `v`, not an off-by-rounding value) — avoids floating-point work on the
            // per-pixel hot path. This does not need to be display-accurate color science; it
            // only needs to be a stable, cheap luminance proxy for change detection.
            let y = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            grayscale[(sy * sig_w + sx) as usize] = y;
        }
    }

    Ok(FrameSignature { source_sequence: frame.sequence, width: sig_w, height: sig_h, grayscale })
}

/// The source index nearest the *center* of bin `i` of `bin_count` equal-width bins spanning
/// `[0, source_len)`.
fn center_sample_index(i: u32, bin_count: u32, source_len: u32) -> u32 {
    let numerator = (2 * i as u64 + 1) * source_len as u64;
    let denominator = 2 * bin_count as u64;
    ((numerator / denominator) as u32).min(source_len.saturating_sub(1))
}

/// Normalized visual difference between two signatures:
///
/// `D = sum(|Aᵢ - Bᵢ|) / (255 * N)`
///
/// `0.0` means identical; `1.0` means every sampled point differs by the maximum possible
/// grayscale delta (e.g. pure black vs. pure white everywhere). This is a **grayscale
/// intensity** difference over a small fixed set of sample points, not a literal "percentage of
/// pixels that changed" — a large, uniform brightness shift over the whole screen and a small,
/// high-contrast UI element appearing can produce similar scores despite being visually very
/// different changes. That's an accepted tradeoff of a lightweight signature, not a bug.
pub fn difference_score(previous: &FrameSignature, current: &FrameSignature) -> Result<f32, ScreenStateError> {
    if previous.width != current.width || previous.height != current.height {
        return Err(ScreenStateError::SignatureMismatch(format!(
            "signature dimensions differ: {}x{} vs {}x{}",
            previous.width, previous.height, current.width, current.height
        )));
    }
    let n = previous.grayscale.len();
    if n == 0 {
        return Err(ScreenStateError::SignatureMismatch("signature has zero samples".into()));
    }

    let sum: u64 = previous.grayscale.iter().zip(current.grayscale.iter()).map(|(&a, &b)| (a as i32 - b as i32).unsigned_abs() as u64).sum();

    Ok(sum as f32 / (255.0 * n as f32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;
    use crate::capture::CaptureSource;

    fn signature(width: u32, height: u32, value: u8) -> FrameSignature {
        FrameSignature { source_sequence: 1, width, height, grayscale: vec![value; (width * height) as usize].into_boxed_slice() }
    }

    fn rgba_frame(width: u32, height: u32, pixels: Vec<[u8; 4]>) -> CapturedFrame {
        let bytes_per_row = width as usize * 4;
        let mut data = vec![0u8; height as usize * bytes_per_row];
        for (i, px) in pixels.iter().enumerate() {
            data[i * 4..i * 4 + 4].copy_from_slice(px);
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

    // ---- Test 1 & 2: difference score range ----

    #[test]
    fn identical_signatures_have_zero_difference() {
        let a = signature(4, 4, 128);
        let b = signature(4, 4, 128);
        assert_eq!(difference_score(&a, &b).unwrap(), 0.0);
    }

    #[test]
    fn maximum_difference_is_one() {
        let a = signature(4, 4, 0);
        let b = signature(4, 4, 255);
        let score = difference_score(&a, &b).unwrap();
        assert!((score - 1.0).abs() < 1e-6, "expected ~1.0, got {score}");
    }

    // ---- Test 3: dimension mismatch ----

    #[test]
    fn signature_dimension_mismatch_is_rejected() {
        let a = signature(4, 4, 100);
        let b = signature(8, 8, 100);
        assert!(matches!(difference_score(&a, &b), Err(ScreenStateError::SignatureMismatch(_))));
    }

    // ---- Test 4: RGBA generation ----

    #[test]
    fn rgba_signature_generation_produces_expected_grayscale() {
        // A solid mid-gray-ish frame: R=100,G=150,B=50 -> Y = (77*100+150*150+29*50)>>8
        // = (7700+22500+1450)>>8 = 31650>>8 = 123.
        let frame = rgba_frame(2, 2, vec![[100, 150, 50, 255]; 4]);
        let config = ScreenStateConfig::new(2, 2, 0.05, 0.02, std::time::Duration::from_millis(1000)).unwrap();
        let sig = generate_signature(&frame, &config).unwrap();
        assert_eq!(sig.width, 2);
        assert_eq!(sig.height, 2);
        assert!(sig.grayscale.iter().all(|&v| v == 123), "{:?}", sig.grayscale);
        assert_eq!(sig.source_sequence, frame.sequence);
    }

    // ---- Test 5: BGRA generation matches equivalent RGBA ----

    #[test]
    fn bgra_signature_generation_matches_rgba_equivalent() {
        let rgba = {
            let frame = rgba_frame(2, 2, vec![[100, 150, 50, 255]; 4]);
            let config = ScreenStateConfig::new(2, 2, 0.05, 0.02, std::time::Duration::from_millis(1000)).unwrap();
            generate_signature(&frame, &config).unwrap()
        };

        let bgra_frame = {
            let width = 2u32;
            let height = 2u32;
            let bytes_per_row = width as usize * 4;
            // Same visual pixel (R=100,G=150,B=50), but byte order swapped: B,G,R,A.
            let px = [50u8, 150, 100, 255];
            let data = vec![px; height as usize * width as usize].concat();
            CapturedFrame {
                sequence: 1,
                captured_at: Instant::now(),
                width,
                height,
                bytes_per_row,
                pixel_format: PixelFormat::Bgra8,
                data: Arc::new(data),
                source: CaptureSource::Display { display_id: 1 },
            }
        };
        let config = ScreenStateConfig::new(2, 2, 0.05, 0.02, std::time::Duration::from_millis(1000)).unwrap();
        let bgra = generate_signature(&bgra_frame, &config).unwrap();

        assert_eq!(rgba.grayscale, bgra.grayscale, "BGRA and RGBA encodings of the same visual pixel must produce the same signature");
    }

    // ---- Test 6: row stride respected ----

    #[test]
    fn row_stride_with_padding_is_respected() {
        let width = 2u32;
        let height = 2u32;
        let tight_row = width as usize * 4; // 8
        let padded_bytes_per_row = tight_row + 16; // extra padding bytes macOS sometimes adds
        let mut data = vec![0u8; height as usize * padded_bytes_per_row];
        // Row 0: two pixels of value 10; row 1 (offset by the padded stride, not width*4): two
        // pixels of value 200. If the code incorrectly assumed row_start = y*width*4, it would
        // read row 1 from the wrong offset (inside row 0's padding) and get the wrong values.
        for x in 0..2usize {
            data[x * 4..x * 4 + 4].copy_from_slice(&[10, 10, 10, 255]);
        }
        let row1_start = padded_bytes_per_row;
        for x in 0..2usize {
            data[row1_start + x * 4..row1_start + x * 4 + 4].copy_from_slice(&[200, 200, 200, 255]);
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
        let config = ScreenStateConfig::new(2, 2, 0.05, 0.02, std::time::Duration::from_millis(1000)).unwrap();
        let sig = generate_signature(&frame, &config).unwrap();

        assert_eq!(sig.grayscale[0], 10, "row 0 must read value 10, not garbage from row padding");
        assert_eq!(sig.grayscale[2], 200, "row 1 must be read from bytes_per_row, not width*bytes_per_pixel");
    }

    #[test]
    fn insufficient_buffer_for_declared_geometry_is_rejected_not_panicking() {
        let frame = CapturedFrame {
            sequence: 1,
            captured_at: Instant::now(),
            width: 100,
            height: 100,
            bytes_per_row: 400,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(vec![0u8; 10]), // wildly too small for the declared 100x100 frame
            source: CaptureSource::Display { display_id: 1 },
        };
        let config = ScreenStateConfig::default();
        let result = generate_signature(&frame, &config);
        assert!(matches!(result, Err(ScreenStateError::InvalidFrame(_))));
    }
}
