//! The CRC-32C checksum, which detects damaged data.

use std::sync::OnceLock;

/// The Castagnoli polynomial, with its bits reversed.
const POLYNOMIAL: u32 = 0x82F6_3B78;

/// `TABLES[n][b]` is the effect of byte `b` followed by `n` zero bytes, which
/// lets eight bytes be handled at a time.
static TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (POLYNOMIAL * (crc & 1));
            bit += 1;
        }
        tables[0][byte] = crc;
        byte += 1;
    }
    let mut n = 1;
    while n < 8 {
        let mut byte = 0;
        while byte < 256 {
            let previous = tables[n - 1][byte];
            tables[n][byte] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            byte += 1;
        }
        n += 1;
    }
    tables
}

/// The checksum of `parts` joined together.
pub fn crc32c(parts: &[&[u8]]) -> u32 {
    !parts.iter().fold(!0, |crc, part| update(crc, part))
}

/// What the checksum of `bytes` is made of, to be used with [`joined`] and [`add`].
pub fn raw(bytes: &[u8]) -> u32 {
    update(0, bytes)
}

/// What [`raw`] would return for bytes that it returned `raw` for, followed by `more`.
pub fn add(raw: u32, more: &[u8]) -> u32 {
    update(raw, more)
}

/// The checksum of `first` followed by bytes for which [`raw`] returned `rest`. Going
/// through those once is enough for several checksums that they are part of.
pub fn joined(first: &[&[u8]], rest: u32, zeros: &Zeros) -> u32 {
    let state = first.iter().fold(!0, |crc, part| update(crc, part));
    !(zeros.follow(state) ^ rest)
}

/// What some number of zero bytes does to a checksum. A checksum of two parts is that of
/// the first, followed by as many zeros as the second is long, combined with what the
/// second is by itself.
pub struct Zeros {
    length: usize,
    /// What they make of each byte of a state.
    tables: OnceLock<Box<[[u32; 256]; 4]>>,
}

impl Zeros {
    pub const fn new(length: usize) -> Zeros {
        Zeros {
            length,
            tables: OnceLock::new(),
        }
    }

    fn follow(&self, state: u32) -> u32 {
        let tables = self.tables.get_or_init(|| {
            let zeros = vec![0; self.length];
            let mut tables = Box::new([[0; 256]; 4]);
            for (place, table) in tables.iter_mut().enumerate() {
                for (byte, entry) in table.iter_mut().enumerate() {
                    *entry = update((byte as u32) << (8 * place), &zeros);
                }
            }
            tables
        });
        let bytes = state.to_le_bytes();
        (0..4).fold(0, |state, place| {
            state ^ tables[place][usize::from(bytes[place])]
        })
    }
}

fn update(mut crc: u32, bytes: &[u8]) -> u32 {
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let value = u64::from_le_bytes(*chunk) ^ u64::from(crc);
        crc = 0;
        for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
            crc ^= TABLES[7 - i][usize::from(byte)];
        }
    }
    for &byte in rest {
        crc = (crc >> 8) ^ TABLES[0][usize::from(crc as u8 ^ byte)];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_can_be_joined() {
        let bytes: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
        for length in [0, 1, 4, 37, 4092, 4096] {
            let zeros = Zeros::new(length);
            let (first, rest) = bytes.split_at(bytes.len() - length);
            let (one, other) = first.split_at(9);
            assert_eq!(joined(&[one, other], raw(rest), &zeros), crc32c(&[&bytes]));
            assert_eq!(joined(&[], raw(rest), &zeros), crc32c(&[rest]));
            assert_eq!(add(raw(one), other), raw(first));
        }
    }

    #[test]
    fn standard_value() {
        assert_eq!(crc32c(&[b"123456789"]), 0xE306_9283);
        assert_eq!(crc32c(&[]), 0);
    }

    #[test]
    fn parts_and_lengths_do_not_matter() {
        let bytes: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37)).collect();
        // One byte at a time never takes the path for eight.
        let slow: Vec<&[u8]> = bytes.chunks(1).collect();
        for split in 0..bytes.len() {
            let (a, b) = bytes.split_at(split);
            assert_eq!(crc32c(&[a, b]), crc32c(&slow));
        }
    }
}
