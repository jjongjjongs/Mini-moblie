use alloc::{format, vec, vec::Vec};

use wie_backend::canvas::{ArgbPixel, VecImageBuffer};
use wie_util::{Result, WieError};

/// The file header and the information header a BMP opens with.
pub const HEADER_SIZE: usize = 14 + 0x28;

const PIXEL_OFFSET_FIELD: usize = 0x0a;
const INFORMATION_SIZE_FIELD: usize = 0x0e;
const WIDTH_FIELD: usize = 0x12;
const HEIGHT_FIELD: usize = 0x16;
const BITS_PER_PIXEL_FIELD: usize = 0x1c;
const COMPRESSION_FIELD: usize = 0x1e;
const PALETTE_SIZE_FIELD: usize = 0x2e;
/// Where the three colour masks of a `BI_BITFIELDS` bitmap are: straight after
/// a 40-byte information header, and at the same place inside the larger ones,
/// which carry them as fields of their own.
const MASKS_FIELD: usize = 0x36;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

const MAX_BITMAP: usize = 4 << 20;

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

/// How many bytes the bitmap whose headers are `header` occupies: the larger
/// of what its file header names and what its pixels need.
///
/// A title hands an image over as a pointer into a block it loaded, and keeps
/// that block; this is how much of it the image is.
pub fn bitmap_length(header: &[u8]) -> Option<usize> {
    if header.len() < HEADER_SIZE || &header[..2] != b"BM" {
        return None;
    }

    let named = u32_at(header, 2) as usize;
    let pixels = u32_at(header, PIXEL_OFFSET_FIELD) as usize;
    let width = u32_at(header, WIDTH_FIELD) as i32;
    let height = (u32_at(header, HEIGHT_FIELD) as i32).unsigned_abs() as usize;
    let depth = u16_at(header, BITS_PER_PIXEL_FIELD) as usize;

    if width <= 0 || height == 0 || depth == 0 || width as usize > MAX_BITMAP || height > MAX_BITMAP {
        return None;
    }

    let stride = (width as usize * depth).div_ceil(32) * 4;
    let needed = (pixels + stride * height).max(named);

    (needed != 0 && needed <= MAX_BITMAP).then_some(needed)
}

/// A bitmap's bits per pixel.
pub fn depth(data: &[u8]) -> Option<u16> {
    (data.len() >= HEADER_SIZE && &data[..2] == b"BM").then(|| u16_at(data, BITS_PER_PIXEL_FIELD))
}

/// A bitmap's width and height, its rows counted whichever way they run.
pub fn size(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < HEADER_SIZE || &data[..2] != b"BM" {
        return None;
    }

    let width = u32_at(data, WIDTH_FIELD) as i32;
    let height = (u32_at(data, HEIGHT_FIELD) as i32).unsigned_abs();

    (width > 0 && height > 0).then_some((width as u32, height))
}

/// A 16-bit bitmap's pixels as the handset holds a picture's: RGB565, the top
/// row first, each row only as long as the picture is wide.
///
/// This is what a title that was told its bitmap *is* the picture writes into
/// it, so the header's row order and colour layout say nothing here.
pub fn native_rows(data: &[u8]) -> Option<Vec<u8>> {
    let (width, height) = size(data)?;
    if u16_at(data, BITS_PER_PIXEL_FIELD) != 16 {
        return None;
    }

    let (width, height) = (width as usize, height as usize);
    let stride = (width * 2).next_multiple_of(4);
    let start = u32_at(data, PIXEL_OFFSET_FIELD) as usize;
    if stride * height > MAX_BITMAP {
        return None;
    }
    let rows = data.get(start..start + stride * height)?;

    Some(rows.chunks_exact(stride).flat_map(|row| row[..width * 2].iter().copied()).collect())
}

/// One colour channel of a direct-colour pixel, scaled to eight bits.
///
/// A mask names where the channel is and how wide; a five-bit channel's top
/// bits are repeated into the bottom ones, so white stays white rather than
/// coming out a shade short of it.
fn channel(value: u32, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }

    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones().min(8);
    let raw = (value & mask) >> shift;
    let raw = raw >> ((mask >> shift).count_ones() - bits);

    let mut out = raw << (8 - bits);
    let mut filled = bits;
    while filled < 8 {
        out |= out >> filled;
        filled *= 2;
    }

    out & 0xff
}

/// Decodes an uncompressed 1, 4, 8, 16, 24 or 32-bit BMP into ARGB pixels,
/// every one opaque. Transparency is the platform's colour key, magenta,
/// applied when the image is drawn.
///
/// Sixteen bits are five of each colour unless the bitmap names masks of its
/// own, which a handset's - five, six and five - always does. 이카리아EX
/// Ep2 draws its whole screen from bitmaps it builds in that format, and
/// stopped on the first one.
pub fn decode(data: &[u8]) -> Result<VecImageBuffer<ArgbPixel>> {
    if data.len() < HEADER_SIZE || &data[..2] != b"BM" {
        return Err(WieError::FatalError("not a bitmap".into()));
    }

    let pixel_offset = u32_at(data, PIXEL_OFFSET_FIELD) as usize;
    let width = u32_at(data, WIDTH_FIELD) as i32;
    let raw_height = u32_at(data, HEIGHT_FIELD) as i32;
    let depth = u16_at(data, BITS_PER_PIXEL_FIELD) as usize;
    let compression = u32_at(data, COMPRESSION_FIELD);

    if !matches!(depth, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(WieError::FatalError(format!("bitmap is {depth} bits per pixel")));
    }
    let direct = depth == 16 || depth == 32;
    if compression != BI_RGB && !(direct && compression == BI_BITFIELDS) {
        return Err(WieError::FatalError(format!("bitmap uses compression {compression}")));
    }

    let masks = if compression == BI_BITFIELDS {
        let masks = data
            .get(MASKS_FIELD..MASKS_FIELD + 12)
            .ok_or_else(|| WieError::FatalError("bitmap masks run past its data".into()))?;
        [u32_at(masks, 0), u32_at(masks, 4), u32_at(masks, 8)]
    } else if depth == 16 {
        [0x7c00, 0x03e0, 0x001f]
    } else {
        [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]
    };

    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs() as usize;
    if width <= 0 || height == 0 || width as usize > MAX_BITMAP || height > MAX_BITMAP {
        return Err(WieError::FatalError(format!("bitmap is {width}x{raw_height}")));
    }
    let width = width as usize;

    let stride = (width * depth).div_ceil(32) * 4;
    if stride * height > MAX_BITMAP {
        return Err(WieError::FatalError("bitmap is too large".into()));
    }

    let mut palette = Vec::new();
    if depth <= 8 {
        let mut count = u32_at(data, PALETTE_SIZE_FIELD) as usize;
        if count == 0 {
            count = 1 << depth;
        }
        if count > 1 << depth {
            return Err(WieError::FatalError(format!("bitmap names {count} palette entries")));
        }

        let start = 14 + u32_at(data, INFORMATION_SIZE_FIELD) as usize;
        let entries = data
            .get(start..start + count * 4)
            .ok_or_else(|| WieError::FatalError("bitmap palette runs past its data".into()))?;
        palette = entries
            .chunks_exact(4)
            .map(|x| 0xff00_0000 | ((x[2] as u32) << 16) | ((x[1] as u32) << 8) | x[0] as u32)
            .collect();
    }

    let rows = data
        .get(pixel_offset..pixel_offset + stride * height)
        .ok_or_else(|| WieError::FatalError("bitmap pixels run past its data".into()))?;

    let mut pixels = vec![0u32; width * height];
    for y in 0..height {
        let source = if top_down { y } else { height - 1 - y };
        let row = &rows[source * stride..];

        for x in 0..width {
            let pixel = match depth {
                24 => 0xff00_0000 | ((row[x * 3 + 2] as u32) << 16) | ((row[x * 3 + 1] as u32) << 8) | row[x * 3] as u32,
                16 | 32 => {
                    let value = if depth == 16 { u16_at(row, x * 2) as u32 } else { u32_at(row, x * 4) };

                    0xff00_0000 | (channel(value, masks[0]) << 16) | (channel(value, masks[1]) << 8) | channel(value, masks[2])
                }
                _ => {
                    let index = match depth {
                        8 => row[x] as usize,
                        4 if x % 2 == 0 => (row[x / 2] >> 4) as usize,
                        4 => (row[x / 2] & 0xf) as usize,
                        _ => ((row[x / 8] >> (7 - x % 8)) & 1) as usize,
                    };

                    *palette
                        .get(index)
                        .ok_or_else(|| WieError::FatalError(format!("bitmap indexes palette entry {index}")))?
                }
            };

            pixels[y * width + x] = pixel;
        }
    }

    Ok(VecImageBuffer::from_raw(width as u32, height as u32, pixels))
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use wie_backend::canvas::Image;

    use super::{HEADER_SIZE, bitmap_length, decode};

    /// A 2x2, 24-bit, bottom-up bitmap: red and green on the top row, blue and
    /// white under them.
    fn bitmap() -> alloc::vec::Vec<u8> {
        let mut data = vec![0u8; HEADER_SIZE];
        data[0] = b'B';
        data[1] = b'M';
        data[0x0a..0x0e].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        data[0x0e..0x12].copy_from_slice(&0x28u32.to_le_bytes());
        data[0x12..0x16].copy_from_slice(&2u32.to_le_bytes());
        data[0x16..0x1a].copy_from_slice(&2u32.to_le_bytes());
        data[0x1c..0x1e].copy_from_slice(&24u16.to_le_bytes());
        // Bottom row first, each padded to a multiple of four bytes.
        data.extend_from_slice(&[0xff, 0, 0, 0xff, 0xff, 0xff, 0, 0]);
        data.extend_from_slice(&[0, 0, 0xff, 0, 0xff, 0, 0, 0]);
        data
    }

    #[test]
    fn a_bottom_up_bitmap_is_read_top_row_first() {
        let data = bitmap();
        assert_eq!(bitmap_length(&data), Some(HEADER_SIZE + 16));

        let image = decode(&data).unwrap();
        assert_eq!((image.width(), image.height()), (2, 2));

        let colours: alloc::vec::Vec<_> = image.colors().iter().map(|x| (x.r, x.g, x.b)).collect();
        assert_eq!(colours, [(0xff, 0, 0), (0, 0xff, 0), (0, 0, 0xff), (0xff, 0xff, 0xff)]);
    }

    /// A 2x1, 16-bit bitmap with five-six-five masks: white, then pure green.
    #[test]
    fn a_565_bitmap_keeps_its_full_range() {
        let mut data = vec![0u8; HEADER_SIZE + 12];
        data[0] = b'B';
        data[1] = b'M';
        data[0x0a..0x0e].copy_from_slice(&((HEADER_SIZE + 12) as u32).to_le_bytes());
        data[0x0e..0x12].copy_from_slice(&0x28u32.to_le_bytes());
        data[0x12..0x16].copy_from_slice(&2u32.to_le_bytes());
        data[0x16..0x1a].copy_from_slice(&1u32.to_le_bytes());
        data[0x1c..0x1e].copy_from_slice(&16u16.to_le_bytes());
        data[0x1e..0x22].copy_from_slice(&3u32.to_le_bytes());
        data[0x36..0x3a].copy_from_slice(&0xf800u32.to_le_bytes());
        data[0x3a..0x3e].copy_from_slice(&0x07e0u32.to_le_bytes());
        data[0x3e..0x42].copy_from_slice(&0x001fu32.to_le_bytes());
        data.extend_from_slice(&[0xff, 0xff, 0xe0, 0x07]);

        let image = decode(&data).unwrap();
        let colours: alloc::vec::Vec<_> = image.colors().iter().map(|x| (x.r, x.g, x.b)).collect();
        assert_eq!(colours, [(0xff, 0xff, 0xff), (0, 0xff, 0)]);
    }
}
