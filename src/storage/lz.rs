//! A fast compression of the LZ77 family. What was there before is replaced by
//! where to find it.
//!
//! Compressed bytes are a list of steps. Each starts with a byte whose upper half
//! is how many bytes follow to be taken as they are, and whose lower half is how
//! many to copy after that, less [`MIN_MATCH`]. If such a number is at least 15,
//! the rest of it follows right after the byte, or after the bytes to take, in
//! bytes that are added up, of which the last one is less than 255. Between the
//! two is how far back the copy begins, as a `u16`. The last step has nothing to
//! copy and ends before that.

use crate::error::{Error, Result};

/// A shorter repetition isn't worth a step.
const MIN_MATCH: usize = 4;
/// How far back a copy can begin.
const WINDOW: usize = u16::MAX as usize;

/// Compresses some bytes, or returns `None` if that saves less than a quarter.
pub fn compress(input: &[u8]) -> Option<Vec<u8>> {
    let most = input.len() - input.len().div_ceil(4);
    let mut output = Vec::new();
    // The last place of each sequence of four bytes, by its hash.
    let bits = input.len().max(1).ilog2().clamp(8, 14);
    let mut places = vec![0u32; 1 << bits];
    let hash = |bytes: u32| (bytes.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as usize;
    // Everything before `done` is in the output.
    let (mut done, mut at, mut misses) = (0, 0, 0);
    while let Some(bytes) = four(input, at) {
        let place = &mut places[hash(bytes)];
        let before = *place as usize;
        *place = at as u32;
        if before >= at || at - before > WINDOW || four(input, before) != Some(bytes) {
            misses += 1;
            // What can't be compressed is passed over faster and faster.
            at += 1 + misses / 64;
            if output.len() + at - done > most {
                return None;
            }
            continue;
        }
        let ends = input[done..at].iter().rev();
        let ends = ends.zip(input[..before].iter().rev());
        let earlier = ends.take_while(|(a, b)| a == b).count();
        let (start, from) = (at - earlier, before - earlier);
        let length = MIN_MATCH + same(&input[before + MIN_MATCH..], &input[at + MIN_MATCH..]);
        at += length;
        write_step(
            &mut output,
            &input[done..start],
            earlier + length,
            start - from,
        );
        if output.len() > most {
            return None;
        }
        done = at;
        misses = 0;
        if let Some(bytes) = four(input, at - 2) {
            places[hash(bytes)] = (at - 2) as u32;
        }
    }
    let rest = &input[done..];
    output.push((rest.len().min(15) as u8) << 4);
    write_rest(&mut output, rest.len());
    output.extend(rest);
    (output.len() <= most).then_some(output)
}

fn four(input: &[u8], at: usize) -> Option<u32> {
    let bytes = input.get(at..)?.first_chunk()?;
    Some(u32::from_le_bytes(*bytes))
}

/// How many bytes two slices have in common at the start.
fn same(a: &[u8], b: &[u8]) -> usize {
    let (a_parts, b_parts) = (a.as_chunks::<8>().0, b.as_chunks::<8>().0);
    let equal = a_parts.iter().zip(b_parts).take_while(|(a, b)| a == b);
    let start = equal.count() * 8;
    let rest = a[start..].iter().zip(&b[start..]);
    start + rest.take_while(|(a, b)| a == b).count()
}

fn write_step(output: &mut Vec<u8>, taken: &[u8], length: usize, back: usize) {
    let length = length - MIN_MATCH;
    output.push((taken.len().min(15) as u8) << 4 | length.min(15) as u8);
    write_rest(output, taken.len());
    output.extend(taken);
    output.extend((back as u16).to_le_bytes());
    write_rest(output, length);
}

/// Writes what half a byte has no space for.
fn write_rest(output: &mut Vec<u8>, number: usize) {
    if let Some(rest) = number.checked_sub(15) {
        output.resize(output.len() + rest / 255, 255);
        output.push((rest % 255) as u8);
    }
}

/// Gets `length` bytes back. Never takes much more memory than these need, even
/// if the input is damaged.
pub fn decompress(mut input: &[u8], length: usize) -> Result<Vec<u8>> {
    // A byte can't stand for more than 255.
    let mut output = Vec::with_capacity(length.min(input.len().saturating_mul(255)));
    loop {
        let [step] = take(&mut input)?;
        let count = read_rest(&mut input, step >> 4, length)?;
        let (taken, rest) = input.split_at_checked(count).ok_or_else(damaged)?;
        input = rest;
        if output.len() + taken.len() > length {
            return Err(damaged());
        }
        output.extend_from_slice(taken);
        if input.is_empty() {
            return match output.len() == length {
                true => Ok(output),
                false => Err(damaged()),
            };
        }
        let back = usize::from(u16::from_le_bytes(take(&mut input)?));
        let mut count = read_rest(&mut input, step & 15, length)? + MIN_MATCH;
        if back == 0 || back > output.len() || output.len() + count > length {
            return Err(damaged());
        }
        // The copy can go on into what it has just written.
        let start = output.len() - back;
        while count > 0 {
            let part = count.min(output.len() - start);
            output.extend_from_within(start..start + part);
            count -= part;
        }
    }
}

/// Reads a number that may not have fit in half a byte. One over `most` is damaged.
fn read_rest(input: &mut &[u8], half: u8, most: usize) -> Result<usize> {
    let mut number = usize::from(half);
    if half == 15 {
        loop {
            let [more] = take(input)?;
            number += usize::from(more);
            if number > most {
                return Err(damaged());
            }
            if more < 255 {
                break;
            }
        }
    }
    Ok(number)
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (taken, rest) = input.split_first_chunk().ok_or_else(damaged)?;
    *input = rest;
    Ok(*taken)
}

fn damaged() -> Error {
    Error::corrupt("a compressed value is damaged")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    /// Bytes that repeat in random ways.
    fn bytes(random: &mut Random) -> Vec<u8> {
        let mut one_of = |numbers: &[u64]| numbers[random.below(numbers.len() as u64) as usize];
        let (length, letters) = (
            one_of(&[0, 3, 20, 300, 5000, 200_000]),
            one_of(&[2, 5, 256]),
        );
        let length = random.below(length + 1) as usize;
        let mut bytes: Vec<u8> = Vec::new();
        while bytes.len() < length {
            let most = [8, 40, 2000][random.below(3) as usize];
            let count = 1 + random.below(most) as usize;
            if random.below(3) == 0 || bytes.is_empty() {
                bytes.extend((0..count).map(|_| random.below(letters) as u8));
            } else {
                let start = random.below(bytes.len() as u64) as usize;
                let end = (start + count).min(bytes.len());
                bytes.extend_from_within(start..end);
            }
        }
        bytes.truncate(length);
        bytes
    }

    #[test]
    fn everything_comes_back() {
        let mut compressed = 0;
        for seed in 0..1500 {
            let input = bytes(&mut Random::new(seed));
            if let Some(output) = compress(&input) {
                assert!(output.len() * 4 <= input.len() * 3, "{seed}");
                assert!(decompress(&output, input.len()).unwrap() == input, "{seed}");
                for length in [input.len() + 1, input.len() - 1] {
                    assert!(decompress(&output, length).is_err(), "{seed}");
                }
                compressed += 1;
            }
        }
        assert!(compressed > 400 && compressed < 1400, "{compressed}");
    }

    #[test]
    fn repetitions_become_small() {
        let size = |input: &[u8]| compress(input).map(|output| output.len());
        assert!(size(&[7; 1_000_000]).unwrap() < 4000);
        let list: String = (0..5000).map(|i| format!("{{\"id\": {i}}}, ")).collect();
        assert!(size(list.as_bytes()).unwrap() < list.len() / 2);
        assert_eq!(size(&[]), None);
        assert_eq!(size(b"abcdefghijklmnopqrstuvwxyz"), None);
        let mut random = Random::new(1);
        let noise: Vec<_> = (0..100_000).map(|_| random.below(256) as u8).collect();
        assert_eq!(size(&noise), None);
    }

    /// Damage gives an error or other bytes, but never a panic.
    #[test]
    fn damaged_bytes_are_safe() {
        let (mut errors, mut others) = (0, 0);
        for seed in 0..3000 {
            let mut random = Random::new(seed);
            let input = bytes(&mut random);
            let Some(mut output) = compress(&input).filter(|_| input.len() < 20_000) else {
                continue;
            };
            let place = random.below(output.len() as u64) as usize;
            match random.below(3) {
                0 => output.truncate(place),
                1 => output[place] = [0, 15, 240, 255][random.below(4) as usize],
                _ => output[place] ^= 1 << random.below(8),
            }
            match decompress(&output, input.len()) {
                Ok(found) => {
                    assert_eq!(found.len(), input.len());
                    others += 1;
                }
                Err(_) => errors += 1,
            }
        }
        assert!(errors > 300 && others > 100, "{errors}, {others}");
    }
}
