//! Paired reachability on a validated DAG, in children-before-parents order.
//! The caller supplies ranked vertices and their edges. Each pair uses two
//! adjacent bits. A vertex counts for one side only if exactly that bit is set.

use crate::{KernelError, buffer, filled};
use alloc::vec::Vec;

/// Bound the number of mask words carried by one pending vertex.
pub const MAX_TIPS: usize = 4096;

pub struct Divergence {
    // Slot 0 means absent. Only the pending frontier needs masks.
    slots: Vec<usize>,
    masks: Vec<Vec<u64>>,
    free: Vec<usize>,
    current: Vec<u64>,
    settled: bool,
    partial: usize,
    tips: usize,
    planes: Vec<[u64; 32]>,
}

impl Divergence {
    /// Positions and hence the maximum count per side fit in 32 bits.
    pub fn new(vertices: usize) -> Result<Self, KernelError> {
        if vertices > u32::MAX as usize {
            return Err(KernelError::InvalidGraph);
        }
        Ok(Self {
            slots: filled(vertices, 0)?,
            masks: Vec::new(),
            free: Vec::new(),
            current: Vec::new(),
            settled: false,
            partial: 0,
            tips: 0,
            planes: Vec::new(),
        })
    }

    /// Begin a fresh batch after draining the previous frontier.
    pub fn begin(&mut self, tips: usize) -> Result<(), KernelError> {
        if tips == 0
            || tips > MAX_TIPS
            || !tips.is_multiple_of(2)
            || self.free.len() != self.masks.len()
        {
            return Err(KernelError::InvalidGraph);
        }
        let width = tips.div_ceil(64);
        self.planes = filled(width, [0; 32])?;
        self.current = filled(width, 0)?;
        self.settled = false;
        self.masks.clear();
        self.free.clear();
        self.partial = 0;
        self.tips = tips;
        Ok(())
    }

    fn slot(&mut self, pos: u32) -> Result<(usize, bool), KernelError> {
        let key = self
            .slots
            .get_mut(pos as usize)
            .ok_or(KernelError::InvalidGraph)?;
        if *key != 0 {
            return Ok((*key - 1, false));
        }
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.masks
                    .try_reserve(1)
                    .map_err(|_| KernelError::Allocation)?;
                let index = self.masks.len();
                self.masks.push(filled(self.planes.len(), 0)?);
                index
            }
        };
        *key = index + 1;
        self.partial += 1;
        Ok((index, true))
    }

    /// Seed one tip. Return true when this position first enters the queue.
    pub fn seed(&mut self, pos: u32, bit: usize) -> Result<bool, KernelError> {
        if self.settled || bit >= self.tips {
            return Err(KernelError::InvalidGraph);
        }
        let (index, fresh) = self.slot(pos)?;
        let mask = &mut self.masks[index];
        if fresh {
            mask.fill(0);
            if !self.tips.is_multiple_of(64) {
                mask[self.tips / 64] = u64::MAX << (self.tips % 64);
            }
        }
        // A seed can fill the last missing bit when all tips coincide.
        let word = &mut mask[bit / 64];
        let add = 1u64 << (bit % 64);
        if *word & add == 0 {
            *word |= add;
            if full(mask) {
                self.partial -= 1;
            }
        }
        Ok(fresh)
    }

    /// Once every pending vertex is common to all tips no ancestor can count.
    pub fn done(&self) -> bool {
        self.partial == 0
    }

    /// Settle one vertex before calling `parent` on each outgoing edge.
    /// Also used to discard the common tail when `done` becomes true.
    pub fn visit(&mut self, pos: u32) -> Result<(), KernelError> {
        let key = self
            .slots
            .get_mut(pos as usize)
            .ok_or(KernelError::InvalidGraph)?;
        let index = key.checked_sub(1).ok_or(KernelError::InvalidGraph)?;
        self.free
            .try_reserve(1)
            .map_err(|_| KernelError::Allocation)?;
        self.free.push(index);
        *key = 0;
        self.settled = true;
        core::mem::swap(&mut self.current, &mut self.masks[index]);
        if !full(&self.current) {
            self.partial -= 1;
            let mut i = 0;
            while i < self.current.len() {
                add(&mut self.planes[i], self.current[i])?;
                i += 1;
            }
        }
        Ok(())
    }

    /// Union the settled vertex into its parent. A complete mask remains
    /// complete, so it leaves the partial count exactly once.
    pub fn parent(&mut self, pos: u32) -> Result<bool, KernelError> {
        if !self.settled {
            return Err(KernelError::InvalidGraph);
        }
        let (index, fresh) = self.slot(pos)?;
        let mask = &mut self.masks[index];
        if fresh {
            mask.copy_from_slice(&self.current);
        } else {
            if full(mask) {
                return Ok(false);
            }
            let mut i = 0;
            while i < mask.len() {
                mask[i] |= self.current[i];
                i += 1;
            }
        }
        if full(mask) {
            self.partial -= 1;
        }
        Ok(fresh)
    }

    pub fn counts(&self) -> Result<Vec<(usize, usize)>, KernelError> {
        if !self.done() || self.tips == 0 {
            return Err(KernelError::InvalidGraph);
        }
        let mut pairs = buffer(self.tips / 2)?;
        let mut i = 0;
        while i < self.tips {
            let planes = &self.planes[i / 64];
            pairs.push((get(planes, i % 64), get(planes, i % 64 + 1)));
            i += 2;
        }
        Ok(pairs)
    }
}

fn full(mask: &[u64]) -> bool {
    let mut i = 0;
    while i < mask.len() {
        if mask[i] != u64::MAX {
            return false;
        }
        i += 1;
    }
    true
}

// Add one bit to each of 64 independent counters in parallel. A carry
// advances only the counters that overflowed the preceding bit plane.
fn add(planes: &mut [u64; 32], bits: u64) -> Result<(), KernelError> {
    let both = bits & (bits >> 1) & 0x5555_5555_5555_5555;
    let mut carry = bits ^ (both | both << 1);
    let mut i = 0;
    while carry != 0 {
        if i == planes.len() {
            return Err(KernelError::Overflow);
        }
        let next = planes[i] & carry;
        planes[i] ^= carry;
        carry = next;
        i += 1;
    }
    Ok(())
}

fn get(planes: &[u64; 32], bit: usize) -> usize {
    let mut i = planes.len();
    let mut n = 0;
    while i > 0 {
        i -= 1;
        n = (n << 1) | ((planes[i] >> bit) & 1) as usize;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_counts_match_transitive_closure() -> Result<(), KernelError> {
        // Every DAG on four topologically numbered vertices, including
        // disconnected roots, diamonds and redundant edges.
        let mut walk = Divergence::new(4)?;
        for edges in 0..64 {
            let mut parents = [0u8; 4];
            let mut reach = [0u8; 4];
            let mut edge = 1;
            for v in 0..4 {
                reach[v] = 1 << v;
                for u in 0..v {
                    if edges & edge != 0 {
                        parents[v] |= 1 << u;
                        reach[v] |= reach[u];
                    }
                    edge <<= 1;
                }
            }
            for pairs in [16, 32, 49, MAX_TIPS / 2] {
                walk.begin(2 * pairs)?;
                let mut pending = [false; 4];
                for pair in 0..pairs {
                    let (a, b) = (pair / 4 % 4, pair % 4);
                    pending[a] |= walk.seed(a as u32, 2 * pair)?;
                    pending[b] |= walk.seed(b as u32, 2 * pair + 1)?;
                }
                for v in (0..4).rev() {
                    if pending[v] {
                        let discard = walk.done();
                        walk.visit(v as u32)?;
                        if !discard {
                            for (u, queued) in pending.iter_mut().enumerate().take(v) {
                                if parents[v] & (1 << u) != 0 {
                                    *queued |= walk.parent(u as u32)?;
                                }
                            }
                        }
                    }
                }
                let counts = walk.counts()?;
                assert_eq!(counts.len(), pairs);
                for (pair, actual) in counts.iter().enumerate() {
                    let (a, b) = (reach[pair / 4 % 4], reach[pair % 4]);
                    assert_eq!(
                        *actual,
                        (
                            (a & !b).count_ones() as usize,
                            (b & !a).count_ones() as usize
                        ),
                        "edges={edges} pair={pair}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_frontier_operations() -> Result<(), KernelError> {
        let mut walk = Divergence::new(2)?;
        for n in [0, 1, MAX_TIPS + 2] {
            assert_eq!(walk.begin(n), Err(KernelError::InvalidGraph));
        }
        walk.begin(2)?;
        assert!(walk.parent(0).is_err());
        assert!(walk.seed(2, 0).is_err());
        assert!(walk.seed(0, 2).is_err());
        assert!(walk.visit(0).is_err());
        assert!(walk.seed(0, 0)?);
        assert!(walk.counts().is_err());
        assert!(walk.begin(2).is_err());
        assert!(!walk.seed(0, 1)?);
        assert!(walk.done());
        walk.visit(0)?;
        assert!(walk.seed(0, 1).is_err());
        assert_eq!(walk.counts()?, [(0, 0)]);
        Ok(())
    }
}
