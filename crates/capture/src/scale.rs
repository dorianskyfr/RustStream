//! Resolution scaling for captured frames.
//!
//! The client may ask for an upper bound on the streamed resolution
//! (`StreamRequest::max_width` / `max_height`, 0 = no limit on that axis).
//! The host honours it by downscaling the BGRA frame before encoding:
//! encoding a smaller picture is the whole point, so the scale happens on
//! the host, before the encoder, not on the client after decoding.
//!
//! Everything here is portable (no Windows code) and allocation-free in
//! steady state: the destination buffer is owned by the caller and reused
//! from frame to frame, like [`crate::rotate::copy_oriented`].

use crate::even;

/// Streamed size for a `src_w × src_h` source under the client's bounds.
///
/// * A bound of 0 means "no limit" on that axis.
/// * The aspect ratio is preserved (integer arithmetic, no float rounding).
/// * It never upscales: without an effective bound the source size is
///   returned (cropped to even dimensions).
/// * Both dimensions are even (minimum 2), as 4:2:0 encoders require.
pub fn target_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (even(src_w), even(src_h));
    }
    // Effective bounds only: a bound at or above the source size would be an
    // upscale (or a no-op), which is never applied.
    let bound_w = if max_w > 0 && max_w < src_w {
        Some(max_w)
    } else {
        None
    };
    let bound_h = if max_h > 0 && max_h < src_h {
        Some(max_h)
    } else {
        None
    };
    let (dst_w, dst_h) = match (bound_w, bound_h) {
        (None, None) => (src_w, src_h),
        (Some(w), None) => (w, shrink(src_h, w, src_w)),
        (None, Some(h)) => (shrink(src_w, h, src_h), h),
        (Some(w), Some(h)) => {
            // The tighter bound wins. Compare w/src_w and h/src_h without
            // floats: w * src_h <= h * src_w  <=>  w/src_w <= h/src_h.
            if u64::from(w) * u64::from(src_h) <= u64::from(h) * u64::from(src_w) {
                (w, shrink(src_h, w, src_w))
            } else {
                (shrink(src_w, h, src_h), h)
            }
        }
    };
    (even(dst_w), even(dst_h))
}

/// `value * bound / reference`, floored, in 64-bit so it cannot overflow
/// for wire-valid dimensions (<= 8192, and harmless well beyond).
fn shrink(value: u32, bound: u32, reference: u32) -> u32 {
    if reference == 0 {
        return value;
    }
    u32::try_from(u64::from(value) * u64::from(bound) / u64::from(reference))
        .unwrap_or(value)
        .max(1)
}

/// Downscales a tightly packed BGRA8 frame (`src_w * 4` bytes per row) to
/// `dst_w × dst_h` with bilinear interpolation, writing into `dst` (resized
/// to `dst_w * dst_h * 4`, reusing its capacity). When the sizes are equal
/// the frame is copied verbatim. This is a downscale path; the caller picks
/// the target with [`target_size`], which never upscales.
pub fn scale_bgra(src: &[u8], src_w: u32, src_h: u32, dst: &mut Vec<u8>, dst_w: u32, dst_h: u32) {
    let (sw, sh, dw, dh) = (
        src_w as usize,
        src_h as usize,
        dst_w as usize,
        dst_h as usize,
    );
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        dst.clear();
        return;
    }
    debug_assert!(src.len() >= sw * sh * 4);
    dst.resize(dw * dh * 4, 0);
    if sw == dw && sh == dh {
        dst.copy_from_slice(&src[..dw * dh * 4]);
        return;
    }
    // Pixel-centre mapping: destination pixel (x, y) samples the source at
    // ((x + 0.5) * sw/dw - 0.5, (y + 0.5) * sh/dh - 0.5), clamped to the
    // source extent, interpolated between the four neighbouring pixels.
    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;
    for y in 0..dh {
        let sy = ((y as f32 + 0.5) * y_ratio - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        for x in 0..dw {
            let sx = ((x as f32 + 0.5) * x_ratio - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f32;
            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let o = (y * dw + x) * 4;
            for c in 0..4 {
                let top = src[i00 + c] as f32 * (1.0 - fx) + src[i10 + c] as f32 * fx;
                let bottom = src[i01 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                dst[o + c] = (top * (1.0 - fy) + bottom * fy).round() as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- target_size ----

    #[test]
    fn no_bound_is_identity() {
        assert_eq!(target_size(1920, 1080, 0, 0), (1920, 1080));
        assert_eq!(target_size(320, 180, 0, 0), (320, 180));
    }

    #[test]
    fn bound_on_one_axis_only() {
        // Width bound only: height follows the ratio.
        assert_eq!(target_size(1920, 1080, 1280, 0), (1280, 720));
        // Height bound only: width follows the ratio.
        assert_eq!(target_size(1920, 1080, 0, 540), (960, 540));
    }

    #[test]
    fn ratio_is_preserved() {
        assert_eq!(target_size(2560, 1440, 1920, 1080), (1920, 1080));
        // Height is the tighter bound here: 1920 * 1080/1200 = 1728.
        assert_eq!(target_size(1920, 1200, 1920, 1080), (1728, 1080));
        // Width is the tighter bound: 1080 * 1280/1920 = 720.
        assert_eq!(target_size(1920, 1080, 1280, 1080), (1280, 720));
    }

    #[test]
    fn never_upscales() {
        assert_eq!(target_size(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(target_size(1280, 720, 1920, 0), (1280, 720));
        assert_eq!(target_size(1280, 720, 0, 1080), (1280, 720));
        // One axis above, one below: only the lower bound applies.
        assert_eq!(target_size(1280, 720, 1920, 360), (640, 360));
    }

    #[test]
    fn odd_inputs_become_even() {
        assert_eq!(target_size(1919, 1079, 0, 0), (1918, 1078));
        // 1079 * 960 / 1919 = 539.7 -> 539 -> even 538.
        assert_eq!(target_size(1919, 1079, 960, 0), (960, 538));
        let (w, h) = target_size(1919, 1079, 1000, 1000);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert!(w <= 1000 && h <= 1000);
        assert!(w >= 2 && h >= 2);
    }

    #[test]
    fn result_always_fits_the_bounds() {
        for (sw, sh, mw, mh) in [
            (2560, 1440, 1920, 1080),
            (1920, 1200, 1920, 1080),
            (3840, 2160, 1280, 720),
            (1366, 768, 1024, 768),
            (800, 600, 640, 480),
        ] {
            let (w, h) = target_size(sw, sh, mw, mh);
            assert!(w <= mw && h <= mh, "{sw}x{sh} -> {w}x{h} exceeds {mw}x{mh}");
            assert!(w <= sw && h <= sh, "{sw}x{sh} -> {w}x{h} upscales");
        }
    }

    // ---- scale_bgra ----

    /// 4x4 pattern with hand-computable values: B = x*40, G = y*40,
    /// R = 200, A = 255.
    fn pattern_4x4() -> Vec<u8> {
        let mut src = vec![0u8; 4 * 4 * 4];
        for y in 0..4usize {
            for x in 0..4usize {
                let i = (y * 4 + x) * 4;
                src[i] = (x * 40) as u8;
                src[i + 1] = (y * 40) as u8;
                src[i + 2] = 200;
                src[i + 3] = 255;
            }
        }
        src
    }

    fn pixel(buf: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * w + x) * 4;
        buf[i..i + 4].try_into().expect("pixel")
    }

    #[test]
    fn identity_copies_verbatim() {
        let src = pattern_4x4();
        let mut dst = Vec::new();
        scale_bgra(&src, 4, 4, &mut dst, 4, 4);
        assert_eq!(dst, src);
    }

    #[test]
    fn exact_2x_downscale_averages_2x2_blocks() {
        // At exactly 2x, each destination pixel samples the centre of a
        // 2x2 source block, i.e. the plain average of its four pixels:
        // B of block (0,0) = (0 + 40 + 0 + 40) / 4 = 20, etc.
        let src = pattern_4x4();
        let mut dst = Vec::new();
        scale_bgra(&src, 4, 4, &mut dst, 2, 2);
        assert_eq!(dst.len(), 2 * 2 * 4);
        assert_eq!(pixel(&dst, 2, 0, 0), [20, 20, 200, 255]);
        assert_eq!(pixel(&dst, 2, 1, 0), [100, 20, 200, 255]);
        assert_eq!(pixel(&dst, 2, 0, 1), [20, 100, 200, 255]);
        assert_eq!(pixel(&dst, 2, 1, 1), [100, 100, 200, 255]);
    }

    #[test]
    fn non_integer_ratio_uses_pixel_centres() {
        // 4x4 -> 3x3 is not tested for exact values (weights are thirds);
        // a 4x2 -> 2x2 case keeps exact halves on x and identity on y.
        let mut src = vec![0u8; 4 * 2 * 4];
        for y in 0..2usize {
            for x in 0..4usize {
                let i = (y * 4 + x) * 4;
                src[i] = (x * 40) as u8; // B
                src[i + 1] = (y * 100) as u8; // G
                src[i + 2] = 0;
                src[i + 3] = 255;
            }
        }
        let mut dst = Vec::new();
        scale_bgra(&src, 4, 2, &mut dst, 2, 2);
        assert_eq!(pixel(&dst, 2, 0, 0), [20, 0, 0, 255]);
        assert_eq!(pixel(&dst, 2, 1, 0), [100, 0, 0, 255]);
        assert_eq!(pixel(&dst, 2, 0, 1), [20, 100, 0, 255]);
        assert_eq!(pixel(&dst, 2, 1, 1), [100, 100, 0, 255]);
    }

    #[test]
    fn solid_colour_stays_solid_and_buffer_is_reused() {
        let src = [10u8, 20, 30, 255].repeat(8 * 8);
        let mut dst = vec![0xEE; 3]; // wrong size on purpose
        scale_bgra(&src, 8, 8, &mut dst, 4, 2);
        assert_eq!(dst.len(), 4 * 2 * 4);
        assert!(
            dst.as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[10, 20, 30, 255])
        );
        // Second call with another size reuses the same allocation.
        let cap = dst.capacity();
        scale_bgra(&src, 8, 8, &mut dst, 2, 2);
        assert_eq!(dst.len(), 2 * 2 * 4);
        assert_eq!(dst.capacity(), cap);
    }
}
