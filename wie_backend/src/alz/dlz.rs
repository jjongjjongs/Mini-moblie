//! ALZip's bzip2, the method an `.alz` entry names as 1.
//!
//! It is bzip2's block coding with bzip2's framing taken off:
//!
//! - `DLZ` and one byte where a bzip2 stream opens with `BZh` and its level;
//! - then each block as bzip2 writes it from the original pointer on - no
//!   block magic, no block CRC, no randomised bit - which is the 24-bit
//!   pointer, the 16-bit map of which byte values are used, the Huffman
//!   tables and selectors, and the symbols up to the end of block.
//!
//! Nothing marks the end, so blocks are read until the entry's stored size is
//! reached; the CRC-32 the entry carries is what says the result is right.
//! 스트라이커즈1945 packs its module this way, the one entry in its archive that
//! is not deflated, as a single block of all 164,200 bytes.

use alloc::{format, vec, vec::Vec};

use wie_util::{Result, WieError};

const MAGIC: &[u8; 3] = b"DLZ";
const GROUP_SIZE: usize = 50;
const MAX_GROUPS: usize = 6;
const MAX_CODE_LENGTH: u32 = 20;
/// No block of a handset's file comes near this; it bounds what a broken
/// stream can make this allocate.
const MAX_BLOCK: usize = 16 << 20;

struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = *self.data.get(self.position >> 3).ok_or_else(|| invalid("runs past its data"))?;
        let bit = (byte >> (7 - (self.position & 7))) & 1;
        self.position += 1;

        Ok(bit as u32)
    }

    fn bits(&mut self, count: u32) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }

        Ok(value)
    }
}

fn invalid(what: &str) -> WieError {
    WieError::FatalError(format!("alz bzip2 entry {what}"))
}

/// A canonical Huffman table: per code length, the first code and where its
/// symbols start in `symbols`.
struct Table {
    first: [u32; MAX_CODE_LENGTH as usize + 2],
    count: [u32; MAX_CODE_LENGTH as usize + 2],
    offset: [usize; MAX_CODE_LENGTH as usize + 2],
    symbols: Vec<u16>,
}

impl Table {
    fn new(lengths: &[u32]) -> Result<Self> {
        let mut count = [0u32; MAX_CODE_LENGTH as usize + 2];
        for &length in lengths {
            if length == 0 || length > MAX_CODE_LENGTH {
                return Err(invalid("has a code length out of range"));
            }
            count[length as usize] += 1;
        }

        let mut first = [0u32; MAX_CODE_LENGTH as usize + 2];
        let mut offset = [0usize; MAX_CODE_LENGTH as usize + 2];
        let (mut code, mut index) = (0u32, 0usize);
        for length in 1..=MAX_CODE_LENGTH as usize {
            first[length] = code;
            offset[length] = index;
            code = (code + count[length]) << 1;
            index += count[length] as usize;
        }

        let mut symbols = Vec::with_capacity(lengths.len());
        for length in 1..=MAX_CODE_LENGTH {
            symbols.extend((0..lengths.len()).filter(|x| lengths[*x] == length).map(|x| x as u16));
        }

        Ok(Self {
            first,
            count,
            offset,
            symbols,
        })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16> {
        let mut code = 0u32;
        for length in 1..=MAX_CODE_LENGTH as usize {
            code = (code << 1) | bits.bit()?;
            let index = code.wrapping_sub(self.first[length]);
            if index < self.count[length] {
                return Ok(self.symbols[self.offset[length] + index as usize]);
            }
        }

        Err(invalid("has a code no table holds"))
    }
}

/// One block, decoded back to the bytes it was made of.
fn block(bits: &mut Bits, out: &mut Vec<u8>) -> Result<()> {
    let origin = bits.bits(24)? as usize;

    let used_groups = bits.bits(16)?;
    let mut used = Vec::with_capacity(256);
    for group in 0..16 {
        if used_groups & (0x8000 >> group) != 0 {
            let map = bits.bits(16)?;
            used.extend((0..16).filter(|x| map & (0x8000 >> x) != 0).map(|x| (group * 16 + x) as u8));
        }
    }
    if used.is_empty() {
        return Err(invalid("uses no byte values"));
    }
    let alphabet = used.len() + 2;

    let groups = bits.bits(3)? as usize;
    let selector_count = bits.bits(15)? as usize;
    if !(2..=MAX_GROUPS).contains(&groups) || selector_count == 0 {
        return Err(invalid("has a table count out of range"));
    }

    let mut order: Vec<u8> = (0..groups as u8).collect();
    let mut selectors = Vec::with_capacity(selector_count);
    for _ in 0..selector_count {
        let mut index = 0;
        while bits.bit()? == 1 {
            index += 1;
            if index >= groups {
                return Err(invalid("selects a table that is not there"));
            }
        }
        let table = order.remove(index);
        order.insert(0, table);
        selectors.push(table);
    }

    let mut tables = Vec::with_capacity(groups);
    for _ in 0..groups {
        let mut length = bits.bits(5)?;
        let mut lengths = Vec::with_capacity(alphabet);
        for _ in 0..alphabet {
            while bits.bit()? == 1 {
                length = if bits.bit()? == 1 { length.wrapping_sub(1) } else { length + 1 };
                if length == 0 || length > MAX_CODE_LENGTH {
                    return Err(invalid("has a code length out of range"));
                }
            }
            lengths.push(length);
        }
        tables.push(Table::new(&lengths)?);
    }

    // The symbols, out of move-to-front and run-length coding.
    let end_of_block = (alphabet - 1) as u16;
    let mut front = used.clone();
    let mut transformed: Vec<u8> = Vec::new();
    let (mut run, mut weight) = (0usize, 1usize);
    let mut selector = 0;
    let mut left = 0;
    let mut table = &tables[0];
    loop {
        if left == 0 {
            let index = *selectors.get(selector).ok_or_else(|| invalid("runs out of selectors"))?;
            table = &tables[index as usize];
            selector += 1;
            left = GROUP_SIZE;
        }
        left -= 1;

        let symbol = table.decode(bits)?;
        if symbol <= 1 {
            run += (symbol as usize + 1) * weight;
            weight <<= 1;
            if run > MAX_BLOCK {
                return Err(invalid("has a run too long"));
            }
            continue;
        }
        if run != 0 {
            transformed.extend(core::iter::repeat_n(front[0], run));
            (run, weight) = (0, 1);
        }
        if symbol == end_of_block {
            break;
        }

        let value = front.remove(symbol as usize - 1);
        front.insert(0, value);
        transformed.push(value);
        if transformed.len() > MAX_BLOCK {
            return Err(invalid("has a block too long"));
        }
    }

    // The Burrows-Wheeler transform, undone.
    let length = transformed.len();
    if origin >= length {
        return Err(invalid("points outside its block"));
    }
    let mut starts = [0usize; 256];
    for &byte in &transformed {
        starts[byte as usize] += 1;
    }
    let mut total = 0;
    for start in starts.iter_mut() {
        let count = *start;
        *start = total;
        total += count;
    }
    let mut next = vec![0u32; length];
    for (index, &byte) in transformed.iter().enumerate() {
        next[starts[byte as usize]] = index as u32;
        starts[byte as usize] += 1;
    }

    // And the run-length coding bzip2 applies before it: four of a byte and
    // then a count of how many more.
    let mut position = next[origin] as usize;
    let (mut last, mut repeated) = (None, 0);
    for _ in 0..length {
        let byte = transformed[position];
        position = next[position] as usize;

        if repeated == 4 {
            out.extend(core::iter::repeat_n(last.unwrap_or(0), byte as usize));
            (last, repeated) = (None, 0);
            continue;
        }
        if Some(byte) == last {
            repeated += 1;
        } else {
            (last, repeated) = (Some(byte), 1);
        }
        out.push(byte);
    }

    Ok(())
}

/// The `stored` bytes an entry's data unpacks to.
pub fn decompress(data: &[u8], stored: usize) -> Result<Vec<u8>> {
    if data.len() < 4 || &data[..3] != MAGIC {
        return Err(invalid("does not open with DLZ"));
    }

    let mut bits = Bits { data, position: 4 * 8 };
    let mut out = Vec::with_capacity(stored);
    while out.len() < stored {
        block(&mut bits, &mut out)?;
    }
    out.truncate(stored);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::decompress;

    /// What bzip2 makes of the text below at level 1, its framing taken off
    /// the way ALZip takes it off: `DLZ\x01`, then the block from its
    /// original pointer on, the end-of-stream marker left trailing.
    const PACKED: &[u8] = &[
        0x44, 0x4c, 0x5a, 0x01, 0x00, 0x00, 0x0c, 0x3a, 0x00, 0x88, 0x00, 0x4c, 0x40, 0x00, 0x04, 0x64, 0x4b, 0x40, 0x00, 0x44, 0x7a, 0x91, 0xa1,
        0x91, 0xb5, 0x08, 0x00, 0x00, 0xf4, 0xdd, 0x1e, 0xa2, 0x79, 0xc9, 0x81, 0xb4, 0x3a, 0x2c, 0x42, 0x11, 0x6c, 0x39, 0xf1, 0x77, 0x24, 0x53,
        0x85, 0x09, 0x01, 0xf7, 0xa2, 0x8b, 0xe0,
    ];

    #[test]
    fn a_dlz_block_unpacks_to_its_text() {
        let mut text: Vec<u8> = b"Mini Mobile ".repeat(3);
        text.extend_from_slice(&[b'a'; 40]);
        text.extend_from_slice(b" 1945");

        assert_eq!(decompress(PACKED, text.len()).unwrap(), text);
    }

    #[test]
    fn a_stream_without_its_mark_is_refused() {
        assert!(decompress(&PACKED[1..], 81).is_err());
    }
}
