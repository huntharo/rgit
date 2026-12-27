//! Parent-edge ancestry from validated compressed adjacency arrays.

pub mod divergence;

use crate::{KernelError, buffer, filled};
use alloc::vec::Vec;

/// Nodes are numbered from zero. The parents of node i occupy
/// `parents[offsets[i]..offsets[i+1]]`. Construct with offsets `[0]` for
/// an empty graph. Repeated edges are allowed and do not change reachability.
#[derive(Debug)]
pub struct Dag<'a> {
    offsets: &'a [usize],
    parents: &'a [usize],
    children_first: Vec<usize>,
}

impl<'a> Dag<'a> {
    /// Validate all edges and compute a children-before-parents topological order.
    pub fn new(offsets: &'a [usize], parents: &'a [usize]) -> Result<Self, KernelError> {
        if offsets.first() != Some(&0) || offsets.last() != Some(&parents.len()) {
            return Err(KernelError::InvalidGraph);
        }
        let nodes = offsets.len() - 1;
        let mut node = 0;
        while node < nodes {
            if offsets[node] > offsets[node + 1] {
                return Err(KernelError::InvalidGraph);
            }
            node += 1;
        }

        let mut children = filled(nodes, 0usize)?;
        let mut edge = 0;
        while edge < parents.len() {
            let parent = parents[edge];
            if parent >= nodes {
                return Err(KernelError::InvalidGraph);
            }
            children[parent] += 1;
            edge += 1;
        }
        let mut order = buffer(nodes)?;
        node = 0;
        while node < nodes {
            if children[node] == 0 {
                order.push(node);
            }
            node += 1;
        }
        let mut queue = 0;
        while queue < order.len() {
            let node = order[queue];
            edge = offsets[node];
            while edge < offsets[node + 1] {
                let parent = parents[edge];
                children[parent] -= 1;
                if children[parent] == 0 {
                    order.push(parent);
                }
                edge += 1;
            }
            queue += 1;
        }
        if order.len() != nodes {
            return Err(KernelError::Cycle);
        }
        Ok(Self {
            offsets,
            parents,
            children_first: order,
        })
    }

    fn marks(&self, tip: usize) -> Result<Vec<u8>, KernelError> {
        let nodes = self.children_first.len();
        if tip >= nodes {
            return Err(KernelError::InvalidGraph);
        }
        let mut marks = filled(nodes, 0u8)?;
        marks[tip] = 1;
        self.propagate(&mut marks);
        Ok(marks)
    }

    fn propagate(&self, marks: &mut [u8]) {
        let mut offset = 0;
        while offset < self.children_first.len() {
            let node = self.children_first[offset];
            let mark = marks[node];
            let mut edge = self.offsets[node];
            while edge < self.offsets[node + 1] {
                marks[self.parents[edge]] |= mark;
                edge += 1;
            }
            offset += 1;
        }
    }

    /// Reflexive reachability along parent edges.
    pub fn is_ancestor(&self, ancestor: usize, tip: usize) -> Result<bool, KernelError> {
        if ancestor >= self.children_first.len() {
            return Err(KernelError::InvalidGraph);
        }
        Ok(self.marks(tip)?[ancestor] != 0)
    }

    /// Count the distinct commits reachable from tip, including tip itself.
    pub fn reachable_count(&self, tip: usize) -> Result<usize, KernelError> {
        let marks = self.marks(tip)?;
        let mut count = 0;
        let mut node = 0;
        while node < marks.len() {
            if marks[node] != 0 {
                count += 1;
            }
            node += 1;
        }
        Ok(count)
    }

    /// Return all undominated common ancestors in ascending node order.
    /// Callers using object IDs can number by OID or sort after mapping back.
    pub fn merge_base_all(&self, left: usize, right: usize) -> Result<Vec<usize>, KernelError> {
        let nodes = self.children_first.len();
        if left >= nodes || right >= nodes {
            return Err(KernelError::InvalidGraph);
        }
        let mut marks = filled(nodes, 0u8)?;
        marks[left] = 1;
        marks[right] |= 2;
        self.propagate(&mut marks);

        const BASE: u8 = 8;
        let mut count = 0;
        let mut offset = 0;
        while offset < nodes {
            let node = self.children_first[offset];
            let mark = marks[node];
            let common = reached_from_both(mark);
            if common && !covered(mark) {
                marks[node] |= BASE;
                count += 1;
            }
            if common || covered(mark) {
                let mut edge = self.offsets[node];
                while edge < self.offsets[node + 1] {
                    marks[self.parents[edge]] |= COVERED;
                    edge += 1;
                }
            }
            offset += 1;
        }

        let mut bases = buffer(count)?;
        let mut node = 0;
        while node < nodes {
            if marks[node] & BASE != 0 {
                bases.push(node);
            }
            node += 1;
        }
        Ok(bases)
    }
}

const COVERED: u8 = 4;

/// A descendant is already a common ancestor, so this node cannot be a best base.
fn covered(mark: u8) -> bool {
    mark & COVERED != 0
}

/// Bits 0 and 1 record reachability from the two tips; other bits are metadata.
pub const fn reached_from_both(mark: u8) -> bool {
    mark & 3 == 3
}

#[test]
fn covered_ancestors_are_not_best_bases() -> Result<(), KernelError> {
    for mark in 0..=255 {
        assert_eq!(covered(mark), mark % 8 >= 4);
    }
    let dag = Dag::new(&[0, 0, 1, 2, 3], &[0, 1, 1])?;
    assert_eq!(dag.merge_base_all(2, 3)?, [1]);
    Ok(())
}
