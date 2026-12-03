//! The pointer drawn into a Desktop Duplication frame (design doc 4.2), kept apart from DXGI so
//! it is tested anywhere. WGC's compositor draws the pointer when `IsCursorCaptureEnabled` is
//! set; Desktop Duplication delivers the desktop without it and reports the pointer's position
//! and shape on their own, so a capture that shows the pointer (`CursorMode::Composited`) draws
//! it here, into the part of the frame under it, read back from the GPU and written again.
//!
//! The three shapes are Windows' own (`DXGI_OUTDUPL_POINTER_SHAPE_TYPE`), drawn as Windows draws
//! them: a monochrome pointer is an AND mask and an XOR mask (white, black, the screen as it is,
//! or the screen inverted), a colour pointer is blended by its alpha, and a masked-colour pointer
//! either replaces a pixel or XORs it, by its mask. Pixels are BGRA, 4 bytes each, and every
//! pixel drawn here is left opaque.

/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE` values.
pub const SHAPE_MONOCHROME: u32 = 1;
pub const SHAPE_COLOR: u32 = 2;
pub const SHAPE_MASKED_COLOR: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeKind {
    /// 1 bit per pixel: `height` rows of AND mask, then `height` rows of XOR mask.
    Monochrome,
    /// BGRA with straight alpha.
    Color,
    /// BGRA whose alpha byte is a mask: 0 replaces the pixel, any other value XORs it.
    MaskedColor,
}

/// A pointer shape as Desktop Duplication reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerShape {
    pub kind: ShapeKind,
    pub width: u32,
    /// The picture's height (a monochrome shape's buffer holds twice as many rows).
    pub height: u32,
    /// Bytes from one row of the buffer to the next.
    pub pitch: u32,
    pub data: Vec<u8>,
}

impl PointerShape {
    /// A shape from `GetFramePointerShape`'s type, width, height and pitch, and its buffer.
    /// `None` for an unknown type or a buffer too short for the sizes given.
    pub fn new(kind: u32, width: u32, height: u32, pitch: u32, data: Vec<u8>) -> Option<Self> {
        let (kind, height, rows, row_bytes) = match kind {
            SHAPE_MONOCHROME => (ShapeKind::Monochrome, height / 2, height, width.div_ceil(8)),
            SHAPE_COLOR => (ShapeKind::Color, height, height, width.checked_mul(4)?),
            SHAPE_MASKED_COLOR => (
                ShapeKind::MaskedColor,
                height,
                height,
                width.checked_mul(4)?,
            ),
            _ => return None,
        };
        let needed = match rows {
            0 => 0,
            rows => (pitch as usize) * (rows as usize - 1) + row_bytes as usize,
        };
        (width > 0 && height > 0 && pitch >= row_bytes && data.len() >= needed).then_some(Self {
            kind,
            width,
            height,
            pitch,
            data,
        })
    }
}

/// A rectangle in a frame's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The part of a `frame`-sized image the pointer covers, with its top-left corner at `at` (the
/// position Desktop Duplication reports, in the output's pixels; it may be partly or wholly off
/// the image). `None` when nothing of it is on the image.
pub fn area(shape: &PointerShape, at: (i32, i32), frame: (u32, u32)) -> Option<Area> {
    let clamp = |v: i64, max: u32| v.clamp(0, i64::from(max)) as u32;
    let (x0, y0) = (i64::from(at.0), i64::from(at.1));
    let left = clamp(x0, frame.0);
    let top = clamp(y0, frame.1);
    let right = clamp(x0 + i64::from(shape.width), frame.0);
    let bottom = clamp(y0 + i64::from(shape.height), frame.1);
    (right > left && bottom > top).then_some(Area {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    })
}

fn bit(row: &[u8], x: usize) -> bool {
    row.get(x / 8).is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
}

fn read(px: &[u8]) -> u32 {
    u32::from_le_bytes([px[0], px[1], px[2], px[3]])
}

fn write(px: &mut [u8], value: u32) {
    px.copy_from_slice(&value.to_le_bytes());
}

/// Draws the pointer, its top-left corner at `at`, into `pixels`: the frame's pixels of
/// `region` (from [`area`]), BGRA, rows `pitch` bytes apart. Returns false, drawing nothing,
/// when `pixels` is too short for the region.
pub fn draw(
    shape: &PointerShape,
    at: (i32, i32),
    region: Area,
    pixels: &mut [u8],
    pitch: usize,
) -> bool {
    let (w, h) = (region.width as usize, region.height as usize);
    if h == 0 || w == 0 || pitch < w * 4 || pixels.len() < pitch * (h - 1) + w * 4 {
        return false;
    }
    // Where the region starts within the shape.
    let sx0 = (i64::from(region.x) - i64::from(at.0)).max(0) as usize;
    let sy0 = (i64::from(region.y) - i64::from(at.1)).max(0) as usize;
    let spitch = shape.pitch as usize;
    for y in 0..h {
        let sy = sy0 + y;
        if sy >= shape.height as usize {
            break;
        }
        let row = &mut pixels[y * pitch..y * pitch + w * 4];
        for x in 0..w {
            let sx = sx0 + x;
            if sx >= shape.width as usize {
                break;
            }
            let px = &mut row[x * 4..x * 4 + 4];
            let dst = read(px);
            let out = match shape.kind {
                ShapeKind::Monochrome => {
                    let and_row = &shape.data[sy * spitch..];
                    let xor_row = &shape.data[(sy + shape.height as usize) * spitch..];
                    let and = if bit(and_row, sx) {
                        0xFFFF_FFFF
                    } else {
                        0xFF00_0000
                    };
                    let xor = if bit(xor_row, sx) { 0x00FF_FFFF } else { 0 };
                    (dst & and) ^ xor
                }
                ShapeKind::Color => {
                    let s = &shape.data[sy * spitch + sx * 4..sy * spitch + sx * 4 + 4];
                    let a = u32::from(s[3]);
                    let d = dst.to_le_bytes();
                    let mix =
                        |s: u8, d: u8| (u32::from(s) * a + u32::from(d) * (255 - a) + 127) / 255;
                    mix(s[0], d[0]) | (mix(s[1], d[1]) << 8) | (mix(s[2], d[2]) << 16)
                }
                ShapeKind::MaskedColor => {
                    let s = read(&shape.data[sy * spitch + sx * 4..sy * spitch + sx * 4 + 4]);
                    if s >> 24 == 0 { s } else { dst ^ s }
                }
            };
            write(px, out | 0xFF00_0000);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREY: u32 = 0xFF80_8080;

    fn image(w: usize, h: usize) -> Vec<u8> {
        std::iter::repeat_n(GREY.to_le_bytes(), w * h)
            .flatten()
            .collect()
    }

    fn px(pixels: &[u8], pitch: usize, x: usize, y: usize) -> u32 {
        read(&pixels[y * pitch + x * 4..])
    }

    #[test]
    fn shapes_are_checked_against_their_buffers() {
        // Monochrome: the buffer holds the AND and the XOR mask, so the picture is half as tall.
        let mono = PointerShape::new(SHAPE_MONOCHROME, 8, 4, 1, vec![0; 4]).unwrap();
        assert_eq!((mono.kind, mono.height), (ShapeKind::Monochrome, 2));
        assert!(PointerShape::new(SHAPE_MONOCHROME, 8, 4, 1, vec![0; 3]).is_none());
        assert!(PointerShape::new(SHAPE_COLOR, 2, 2, 8, vec![0; 16]).is_some());
        assert!(PointerShape::new(SHAPE_COLOR, 2, 2, 4, vec![0; 16]).is_none());
        assert!(PointerShape::new(SHAPE_MASKED_COLOR, 2, 2, 8, vec![0; 15]).is_none());
        assert!(PointerShape::new(3, 2, 2, 8, vec![0; 16]).is_none());
        assert!(PointerShape::new(SHAPE_COLOR, 0, 0, 0, Vec::new()).is_none());
    }

    #[test]
    fn the_area_is_clipped_to_the_frame() {
        let shape = PointerShape::new(SHAPE_COLOR, 32, 32, 128, vec![0; 32 * 128]).unwrap();
        assert_eq!(
            area(&shape, (10, 20), (100, 100)),
            Some(Area {
                x: 10,
                y: 20,
                width: 32,
                height: 32
            })
        );
        assert_eq!(
            area(&shape, (-8, 90), (100, 100)),
            Some(Area {
                x: 0,
                y: 90,
                width: 24,
                height: 10
            })
        );
        assert_eq!(area(&shape, (100, 0), (100, 100)), None);
        assert_eq!(area(&shape, (-32, 0), (100, 100)), None);
    }

    #[test]
    fn a_monochrome_pointer_is_white_black_clear_or_inverting() {
        // Four pixels on one row: AND 0011, XOR 0101.
        let shape =
            PointerShape::new(SHAPE_MONOCHROME, 4, 2, 1, vec![0b0011_0000, 0b0101_0000]).unwrap();
        let region = area(&shape, (0, 0), (4, 1)).unwrap();
        let mut pixels = image(4, 1);
        assert!(draw(&shape, (0, 0), region, &mut pixels, 16));
        // AND 0 XOR 0 black, AND 0 XOR 1 white, AND 1 XOR 0 the screen, AND 1 XOR 1 inverted.
        assert_eq!(px(&pixels, 16, 0, 0), 0xFF00_0000);
        assert_eq!(px(&pixels, 16, 1, 0), 0xFFFF_FFFF);
        assert_eq!(px(&pixels, 16, 2, 0), GREY);
        assert_eq!(px(&pixels, 16, 3, 0), 0xFF7F_7F7F);
    }

    #[test]
    fn a_colour_pointer_is_blended_by_its_alpha() {
        // Opaque red, transparent, half-transparent white.
        let data = [0, 0, 255, 255, 9, 9, 9, 0, 255, 255, 255, 128].to_vec();
        let shape = PointerShape::new(SHAPE_COLOR, 3, 1, 12, data).unwrap();
        let mut pixels = image(3, 1);
        assert!(draw(
            &shape,
            (0, 0),
            area(&shape, (0, 0), (3, 1)).unwrap(),
            &mut pixels,
            12
        ));
        assert_eq!(px(&pixels, 12, 0, 0), 0xFFFF_0000);
        assert_eq!(px(&pixels, 12, 1, 0), GREY);
        assert_eq!(px(&pixels, 12, 2, 0), 0xFFC0_C0C0);
    }

    #[test]
    fn a_masked_colour_pointer_replaces_or_xors() {
        // Mask 0: replaced by blue; mask 0xFF: XOR with white inverts.
        let data = [255, 0, 0, 0, 255, 255, 255, 255].to_vec();
        let shape = PointerShape::new(SHAPE_MASKED_COLOR, 2, 1, 8, data).unwrap();
        let mut pixels = image(2, 1);
        assert!(draw(
            &shape,
            (0, 0),
            area(&shape, (0, 0), (2, 1)).unwrap(),
            &mut pixels,
            8
        ));
        assert_eq!(px(&pixels, 8, 0, 0), 0xFF00_00FF);
        assert_eq!(px(&pixels, 8, 1, 0), 0xFF7F_7F7F);
    }

    #[test]
    fn a_pointer_partly_off_the_frame_draws_its_visible_part() {
        // A 2x2 opaque white pointer at (-1, -1) on a 2x2 frame covers pixel (0, 0) only.
        let shape = PointerShape::new(SHAPE_COLOR, 2, 2, 8, vec![255; 16]).unwrap();
        let region = area(&shape, (-1, -1), (2, 2)).unwrap();
        assert_eq!(
            region,
            Area {
                x: 0,
                y: 0,
                width: 1,
                height: 1
            }
        );
        // The region read back is one pixel, in a row with padding.
        let mut pixels = image(2, 1);
        assert!(draw(&shape, (-1, -1), region, &mut pixels, 8));
        assert_eq!(px(&pixels, 8, 0, 0), 0xFFFF_FFFF);
        assert_eq!(px(&pixels, 8, 1, 0), GREY);
        // A buffer too short for the region draws nothing.
        assert!(!draw(
            &shape,
            (-1, -1),
            Area { width: 3, ..region },
            &mut pixels,
            8
        ));
    }
}
