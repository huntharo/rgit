//! Git's network-order 64-bit EWAH representation.

use super::{Error, take, take_u32};

const RUN_MASK: u64 = (1 << 32) - 1;

#[derive(Clone)]
pub(crate) struct Bits(Vec<u64>);

impl Bits {
    pub(crate) fn new(count: usize) -> Self {
        Self(vec![0; count.div_ceil(64)])
    }

    pub(crate) fn clear(&mut self) {
        self.0.fill(0);
    }

    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).any(|(&a, &b)| (a & b) != 0)
    }

    pub(crate) fn set(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    pub(crate) fn has(&self, index: usize) -> bool {
        self.0[index / 64] & (1 << (index % 64)) != 0
    }

    pub(crate) fn or(&mut self, other: &Self) {
        self.combine(other, |a, b| a | b);
    }

    pub(crate) fn and(&mut self, other: &Self) {
        self.combine(other, |a, b| a & b);
    }

    pub(crate) fn and_not(&mut self, other: &Self) {
        self.combine(other, |a, b| a & !b);
    }

    pub(crate) fn xor(&mut self, other: &Self) {
        self.combine(other, |a, b| a ^ b);
    }

    fn combine(&mut self, other: &Self, op: impl Fn(u64, u64) -> u64) {
        for (word, &rhs) in self.0.iter_mut().zip(&other.0) {
            *word = op(*word, rhs);
        }
    }

    /// Set positions in ascending order, visiting one word at a time.
    pub(super) fn positions(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(word, &bits)| {
            let mut rest = bits;
            std::iter::from_fn(move || {
                (rest != 0).then(|| {
                    let bit = rest.trailing_zeros() as usize;
                    rest &= rest - 1;
                    word * 64 + bit
                })
            })
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.0.iter().map(|word| word.count_ones() as usize).sum()
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let mut words = vec![0u64];
        let mut rlw = 0usize;
        let mut cursor = 0;
        while cursor < self.0.len() {
            let run_word = self.0[cursor];
            let start = cursor;
            if matches!(run_word, 0 | u64::MAX) {
                while self.0.get(cursor) == Some(&run_word) {
                    cursor += 1;
                }
            }
            let run = cursor - start;
            let start = cursor;
            while self
                .0
                .get(cursor)
                .is_some_and(|word| !matches!(*word, 0 | u64::MAX))
            {
                cursor += 1;
            }
            words[rlw] = u64::from(run_word == u64::MAX)
                | ((run as u64) << 1)
                | (((cursor - start) as u64) << 33);
            words.extend_from_slice(&self.0[start..cursor]);
            if cursor < self.0.len() {
                rlw = words.len();
                words.push(0);
            }
        }
        out.extend_from_slice(&((self.0.len() * 64) as u32).to_be_bytes());
        out.extend_from_slice(&(words.len() as u32).to_be_bytes());
        for word in words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&(rlw as u32).to_be_bytes());
    }
}

pub(crate) struct Ewah<'a> {
    data: &'a [u8],
    bits: usize,
    tail: usize,
}

impl<'a> Ewah<'a> {
    pub(crate) fn parse(input: &mut &'a [u8], max: usize) -> Result<Self, Error> {
        let bits = take_u32(input)? as usize;
        let count = take_u32(input)? as usize;
        if bits.div_ceil(64) > max.div_ceil(64) || count == 0 {
            return Err(Error::Malformed("bitmap EWAH dimensions"));
        }
        let data = take(
            input,
            count.checked_mul(8).ok_or(Error::Limit("EWAH words"))?,
        )?;
        let tail = take_u32(input)? as usize;
        let bitmap = Self { data, bits, tail };
        bitmap.validate(max)?;
        Ok(bitmap)
    }

    fn validate(&self, max: usize) -> Result<(), Error> {
        let mut remaining = self.data;
        let mut offset = 0;
        let mut last = 0;
        let mut cursor = 0usize;
        let mut final_word = 0u64;
        let max_words = self.bits.div_ceil(64);
        while !remaining.is_empty() {
            last = offset;
            let Some((head, rest)) = remaining.split_first_chunk::<8>() else {
                return Err(Error::Malformed("truncated bitmap"));
            };
            remaining = rest;
            let rlw = u64::from_be_bytes(*head);
            let repeat = ((rlw >> 1) & RUN_MASK) as usize;
            let literals = (rlw >> 33) as usize;
            let end = cursor
                .checked_add(repeat)
                .and_then(|n| n.checked_add(literals))
                .ok_or(Error::Malformed("bitmap EWAH run length"))?;
            if end > max_words {
                return Err(Error::Malformed("bitmap EWAH run length"));
            }
            if repeat != 0 {
                final_word = 0u64.wrapping_sub(rlw & 1);
            }
            cursor += repeat;
            if literals != 0 {
                let lit_bytes = literals
                    .checked_mul(8)
                    .ok_or(Error::Malformed("truncated bitmap"))?;
                let (lit_slice, rest) = remaining
                    .split_at_checked(lit_bytes)
                    .ok_or(Error::Malformed("truncated bitmap"))?;
                remaining = rest;
                let last_chunk = &lit_slice[lit_bytes - 8..];
                final_word = u64::from_be_bytes([
                    last_chunk[0],
                    last_chunk[1],
                    last_chunk[2],
                    last_chunk[3],
                    last_chunk[4],
                    last_chunk[5],
                    last_chunk[6],
                    last_chunk[7],
                ]);
                cursor += literals;
            }
            offset += 1 + literals;
        }
        let padding = self.bits.min(max) % 64;
        if cursor != max_words || last != self.tail || (padding != 0 && final_word >> padding != 0)
        {
            return Err(Error::Malformed("bitmap EWAH extent or RLW position"));
        }
        Ok(())
    }

    fn visit(&self, max: usize, mut run: impl FnMut(usize, usize, u64)) -> Result<(), Error> {
        let mut remaining = self.data;
        let mut offset = 0;
        let mut last = 0;
        let mut cursor = 0usize;
        let mut final_word = 0;
        let max_words = self.bits.div_ceil(64);
        while !remaining.is_empty() {
            last = offset;
            let Some((head, rest)) = remaining.split_first_chunk::<8>() else {
                return Err(Error::Malformed("truncated bitmap"));
            };
            remaining = rest;
            let rlw = u64::from_be_bytes(*head);
            let repeat = ((rlw >> 1) & RUN_MASK) as usize;
            let literals = (rlw >> 33) as usize;
            let end = cursor
                .checked_add(repeat)
                .and_then(|n| n.checked_add(literals))
                .ok_or(Error::Malformed("bitmap EWAH run length"))?;
            if end > max_words {
                return Err(Error::Malformed("bitmap EWAH run length"));
            }
            if repeat != 0 {
                final_word = 0u64.wrapping_sub(rlw & 1);
                run(cursor, repeat, final_word);
            }
            cursor += repeat;
            let lit_bytes = literals
                .checked_mul(8)
                .ok_or(Error::Malformed("truncated bitmap"))?;
            let (lit_slice, rest) = remaining
                .split_at_checked(lit_bytes)
                .ok_or(Error::Malformed("truncated bitmap"))?;
            remaining = rest;
            for chunk in lit_slice.as_chunks::<8>().0 {
                final_word = u64::from_be_bytes(*chunk);
                run(cursor, 1, final_word);
                cursor += 1;
            }
            offset += 1 + literals;
        }
        let padding = self.bits.min(max) % 64;
        if cursor != max_words || last != self.tail || (padding != 0 && final_word >> padding != 0)
        {
            return Err(Error::Malformed("bitmap EWAH extent or RLW position"));
        }
        Ok(())
    }

    pub(crate) fn xor_into(&self, max: usize, bits: &mut Bits) -> Result<(), Error> {
        self.visit(max, |start, len, word| {
            if word != 0 {
                for output in &mut bits.0[start..start + len] {
                    *output ^= word;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewah_checks_literal_extent_and_final_run_word_position() -> Result<(), Error> {
        // Two RLWs. The first emits one zero-run word and then a literal.
        // The second emits a literal with only two addressable bits.
        let mut wire = Vec::new();
        wire.extend(130u32.to_be_bytes());
        wire.extend(4u32.to_be_bytes());
        for word in [(1u64 << 33) | 2, (1 << 63) | 1, 1 << 33, 3] {
            wire.extend(word.to_be_bytes());
        }
        wire.extend(2u32.to_be_bytes());
        let mut input = wire.as_slice();
        let mut bits = Bits::new(130);
        Ewah::parse(&mut input, 130)?.xor_into(130, &mut bits)?;
        assert!(input.is_empty());
        let set: Vec<_> = (0..130).filter(|&i| bits.has(i)).collect();
        assert_eq!(set, [64, 127, 128, 129]);

        for end in 0..wire.len() {
            assert!(Ewah::parse(&mut &wire[..end], 130).is_err(), "length {end}");
        }
        for tail in [0u32, 1, 3, 4, u32::MAX] {
            let mut changed = wire.clone();
            changed[40..].copy_from_slice(&tail.to_be_bytes());
            assert!(
                Ewah::parse(&mut changed.as_slice(), 130).is_err(),
                "RLW {tail}"
            );
        }
        assert!(Ewah::parse(&mut wire.as_slice(), 129).is_err());
        for padding in 2..64 {
            let mut changed = wire.clone();
            changed[32..40].copy_from_slice(&(3u64 | 1 << padding).to_be_bytes());
            assert!(
                Ewah::parse(&mut changed.as_slice(), 130).is_err(),
                "padding {padding}"
            );
        }
        Ok(())
    }

    #[test]
    fn bitmap_operations_match_a_seeded_boolean_oracle() -> Result<(), Error> {
        let mut seed = 407u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for size in [0, 1, 63, 64, 65, 127, 128, 129, 257, 4097] {
            for round in 0..32 {
                let mut a = Bits::new(size);
                let mut b = Bits::new(size);
                let left: Vec<_> = (0..size)
                    .map(|i| {
                        let value = if i < 128 && round % 2 == 0 {
                            round % 4 == 0
                        } else {
                            random() & 1 != 0
                        };
                        if value {
                            a.set(i);
                        }
                        value
                    })
                    .collect();
                let right: Vec<_> = (0..size)
                    .map(|i| {
                        let value = random() & 3 == 0;
                        if value {
                            b.set(i);
                        }
                        value
                    })
                    .collect();
                let mut wire = Vec::new();
                a.encode(&mut wire);
                let mut bytes = wire.as_slice();
                let encoded = Ewah::parse(&mut bytes, size)?;
                assert!(bytes.is_empty());
                let mut round_trip = Bits::new(size);
                encoded.xor_into(size, &mut round_trip)?;
                assert_eq!(a.0, round_trip.0);
                let mut union = a.clone();
                union.or(&b);
                let mut intersection = a.clone();
                intersection.and(&b);
                let mut difference = a.clone();
                difference.and_not(&b);
                assert_eq!(
                    intersection.count(),
                    left.iter().zip(&right).filter(|&(a, b)| *a && *b).count()
                );
                for i in 0..size {
                    assert_eq!(
                        (union.has(i), intersection.has(i), difference.has(i)),
                        (
                            left[i] || right[i],
                            left[i] && right[i],
                            left[i] && !right[i]
                        )
                    );
                }
            }
        }
        Ok(())
    }
}
