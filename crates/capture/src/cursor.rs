//! Conversion of DXGI pointer shapes to tightly packed RGBA8.
//!
//! Desktop Duplication reports pointer shapes in one of two layouts
//! (`DXGI_OUTDUPL_POINTER_SHAPE_INFO`):
//!
//! * **Colour** (`DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR`, and masked colour,
//!   which shares the layout): 32-bit BGRA pixels, `Pitch` bytes per row.
//!   The alpha channel is *premultiplied* and is copied through unchanged:
//!   the client blends the shape exactly as the host compositor would.
//!   (Masked colour gives some pixels an alpha of 0 where the desktop
//!   would invert what is underneath; inversion cannot be reproduced by
//!   alpha blending, so those pixels are simply passed through like the
//!   colour ones — a known, documented approximation.)
//! * **Monochrome**: a 1-bit-per-pixel AND mask stacked on top of a
//!   1-bit-per-pixel XOR mask, so the buffer height is twice the cursor
//!   height. Bits are stored most-significant-bit first within each byte.
//!
//! Everything here is portable and pure; the DXGI calls that fill the
//! buffers live in [`crate::dxgi`]. Buffer contract (as with
//! [`crate::rotate::copy_oriented`]): `src` must hold at least
//! `pitch * (h - 1) + row_bytes` bytes, where `row_bytes` is `w * 4` for
//! colour shapes and the mask row length implied by `pitch` for monochrome
//! shapes.

/// Converts a colour DXGI shape (BGRA, `pitch` bytes per row) to tightly
/// packed RGBA8 of `w * h * 4` bytes, swapping the red and blue channels
/// and preserving alpha as-is (premultiplied).
pub fn color_to_rgba(src_bgra: &[u8], w: u32, h: u32, pitch: usize) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let row = w * 4;
    debug_assert!(pitch >= row);
    debug_assert!(h == 0 || src_bgra.len() >= pitch * (h - 1) + row);
    let mut out = vec![0u8; row * h];
    for (d, s) in out.chunks_exact_mut(row).zip(src_bgra.chunks(pitch.max(1))) {
        for (px, spx) in d
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(s.as_chunks::<4>().0)
        {
            px[0] = spx[2]; // R
            px[1] = spx[1]; // G
            px[2] = spx[0]; // B
            px[3] = spx[3]; // A (premultiplied, unchanged)
        }
    }
    out
}

/// Converts a monochrome DXGI shape to tightly packed RGBA8. `h_total` is
/// the buffer height reported by DXGI: the AND mask occupies the first
/// `h_total / 2` rows and the XOR mask the remaining rows, each row
/// `pitch` bytes with 1 bit per pixel, MSB first. The output has
/// `w * (h_total / 2) * 4` bytes.
///
/// Classic Windows semantics per pixel:
///
/// | AND | XOR | Result |
/// |---|---|---|
/// | 0 | 0 | opaque black |
/// | 0 | 1 | opaque white |
/// | 1 | 0 | transparent (desktop shows through) |
/// | 1 | 1 | invert the desktop — cannot be expressed as a pixel, so it is rendered as semi-transparent black and documented as such |
pub fn monochrome_to_rgba(and_xor: &[u8], w: u32, h_total: u32, pitch: usize) -> Vec<u8> {
    let (w, h) = (w as usize, (h_total / 2) as usize);
    debug_assert!(pitch * 8 >= w);
    debug_assert!(and_xor.len() >= pitch * (h_total as usize));
    let mut out = vec![0u8; w * h * 4];
    let bit = |mask: &[u8], y: usize, x: usize| -> bool {
        let byte = mask[y * pitch + x / 8];
        byte & (0x80 >> (x % 8)) != 0
    };
    for y in 0..h {
        for x in 0..w {
            let and = bit(and_xor, y, x);
            let xor = bit(and_xor, y + h, x);
            let px = match (and, xor) {
                (false, false) => [0, 0, 0, 255],
                (false, true) => [255, 255, 255, 255],
                (true, false) => [0, 0, 0, 0],
                // Inversion approximated as semi-transparent black.
                (true, true) => [0, 0, 0, 128],
            };
            out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_swaps_channels_keeps_alpha_and_drops_pitch() {
        // 2×1 BGRA pixels with 4 bytes of pitch padding after the row.
        let src: [u8; 12] = [
            10, 20, 30, 40, // B, G, R, A
            50, 60, 70, 255, // B, G, R, A
            0xEE, 0xEE, 0xEE, 0xEE, // padding (pitch = 12, single row)
        ];
        let out = color_to_rgba(&src, 2, 1, 12);
        assert_eq!(out, [30, 20, 10, 40, 70, 60, 50, 255]);
    }

    #[test]
    fn color_two_rows_follow_pitch() {
        // 1×2, pitch 8: second row starts at offset 8, not 4.
        let src: [u8; 16] = [
            1, 2, 3, 4, 0xEE, 0xEE, 0xEE, 0xEE, //
            5, 6, 7, 8, 0xEE, 0xEE, 0xEE, 0xEE,
        ];
        let out = color_to_rgba(&src, 1, 2, 8);
        assert_eq!(out, [3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn monochrome_all_four_combinations() {
        // w = 8, cursor height 1, buffer height 2, pitch 1.
        // AND bits (x0..x7): 0 0 1 1 0 0 1 1  -> 0x33
        // XOR bits (x0..x7): 0 1 0 1 1 0 1 0  -> 0x5A
        let src: [u8; 2] = [0x33, 0x5A];
        let out = monochrome_to_rgba(&src, 8, 2, 1);
        let expected: [[u8; 4]; 8] = [
            [0, 0, 0, 255],       // AND 0, XOR 0: black
            [255, 255, 255, 255], // AND 0, XOR 1: white
            [0, 0, 0, 0],         // AND 1, XOR 0: transparent
            [0, 0, 0, 128],       // AND 1, XOR 1: invert (approximated)
            [255, 255, 255, 255], // white
            [0, 0, 0, 255],       // black
            [0, 0, 0, 128],       // invert
            [0, 0, 0, 0],         // transparent
        ];
        assert_eq!(out.len(), 8 * 4);
        for (px, want) in out.as_chunks::<4>().0.iter().zip(expected.iter()) {
            assert_eq!(px, want);
        }
    }

    #[test]
    fn monochrome_respects_pitch_padding() {
        // w = 4, cursor height 1, pitch 2: the second byte of each mask row
        // is padding and must be ignored even when full of set bits.
        let src: [u8; 4] = [
            0x00, 0xFF, // AND row: all zero bits -> black/white by XOR
            0xF0, 0xFF, // XOR row: first 4 bits set -> white
        ];
        let out = monochrome_to_rgba(&src, 4, 2, 2);
        assert_eq!(out, [255, 255, 255, 255].repeat(4));
    }

    #[test]
    fn monochrome_partial_byte_tail_is_masked() {
        // w = 5 with all AND/XOR bits zero beyond the used bits in the byte:
        // bits 5..7 of each byte are set but describe no pixel.
        let src: [u8; 2] = [0x07, 0x07];
        let out = monochrome_to_rgba(&src, 5, 2, 1);
        assert_eq!(out.len(), 5 * 4);
        assert_eq!(out, [0, 0, 0, 255].repeat(5));
    }
}
