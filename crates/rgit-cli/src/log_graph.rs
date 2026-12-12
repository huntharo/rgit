//! ASCII layout of the active parent lanes for topologically ordered commits.

use std::collections::{HashMap, HashSet};

use rgit_core::ObjectId;

#[derive(Default)]
pub(crate) struct Graph {
    lanes: Vec<ObjectId>,
    // Parent lanes that were moving left on the preceding collapse row.
    descending: HashSet<ObjectId>,
    #[cfg(test)]
    work: usize,
}

pub(crate) struct Row {
    pub(crate) shift: Option<Vec<u8>>,
    pub(crate) commit: Vec<u8>,
    pub(crate) split: Option<Vec<u8>>,
    pub(crate) collapse: Option<Vec<u8>>,
    pub(crate) padding: Vec<u8>,
}

impl Graph {
    pub(crate) fn padding(&self) -> Vec<u8> {
        lane_markers(self.lanes.len(), self.lanes.len())
    }

    pub(crate) fn advance(&mut self, id: ObjectId, parents: &[ObjectId]) -> Row {
        let column = self
            .lanes
            .iter()
            .position(|lane| *lane == id)
            .unwrap_or_else(|| {
                self.lanes.push(id);
                self.lanes.len() - 1
            });
        let old_width = self.lanes.len();
        let old_descending = std::mem::take(&mut self.descending);
        // Insert the parent edges at the commit column, then compact duplicate
        // edges in their left-to-right order. Gaps in the expanded picture
        // are drawn before continuing with the compacted lanes.
        let expanded: Vec<_> = self.lanes[..column]
            .iter()
            .chain(parents)
            .chain(&self.lanes[column + 1..])
            .copied()
            .collect();
        let mut seen = HashSet::with_capacity(expanded.len());
        self.lanes = expanded
            .iter()
            .filter(|&&edge| seen.insert(edge))
            .copied()
            .collect();
        let width = old_width.max(expanded.len());
        let extra = parents.len().saturating_sub(1);
        let shift = (extra > 0 && column + 1 < old_width).then(|| {
            let mut row = lane_markers(column + 1, width);
            for slot in column + 1..old_width {
                row[2 * slot + 1] = b'\\';
            }
            if extra > 1 {
                for cell in &mut row[2 * old_width..2 * (old_width + extra) - 1] {
                    *cell = b'_';
                }
            }
            row
        });
        let mut commit = lane_markers(column + 1, width);
        commit[2 * column] = b'*';
        for slot in column + 1..old_width {
            let continues = parents.len() == 1
                && old_descending.contains(&expanded[slot])
                && parents.first() == expanded.get(slot);
            commit[2 * (slot + extra)] = if continues { b'/' } else { b'|' };
        }
        if extra >= 2 {
            let end = 2 * (column + extra - 1);
            commit[2 * column + 1..end].fill(b'-');
            commit[end] = b'.';
        }
        let split = (extra != 0).then(|| {
            let mut row = lane_markers(expanded.len(), width);
            for arm in 0..extra {
                row[2 * (column + arm) + 1] = b'\\';
                row[2 * (column + arm + 1)] = b' ';
            }
            row
        });
        let positions: HashMap<_, _> = self
            .lanes
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i))
            .collect();
        let mut collapse = vec![b' '; 2 * width];
        let mut spans = vec![0isize; 2 * width + 1];
        let mut moved = false;
        for (slot, edge) in expanded.iter().enumerate() {
            // A root leaves an empty slot in the old picture.
            let from = slot + usize::from(parents.is_empty() && slot >= column);
            let to = positions[edge];
            if from == to {
                collapse[2 * to] = b'|';
            } else {
                moved = true;
                self.descending.insert(*edge);
                collapse[2 * from - 1] = b'/';
                if from > to + 1 {
                    spans[2 * to + 1] += 1;
                    spans[2 * from - 1] -= 1;
                }
            }
        }
        let mut crossed = 0;
        for (cell, delta) in collapse.iter_mut().zip(spans) {
            crossed += delta;
            if crossed != 0 && *cell == b' ' {
                *cell = b'_';
            }
        }
        #[cfg(test)]
        {
            self.work += old_width + parents.len() + expanded.len() + self.lanes.len() + width;
        }
        Row {
            shift,
            commit,
            split,
            collapse: moved.then_some(collapse),
            padding: lane_markers(self.lanes.len(), width),
        }
    }
}

fn lane_markers(lanes: usize, width: usize) -> Vec<u8> {
    let mut row = vec![b' '; 2 * width];
    for slot in 0..lanes {
        row[2 * slot] = b'|';
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_work_scales_with_commits_and_active_width() -> Result<(), rgit_core::Error> {
        fn id(n: usize) -> Result<ObjectId, rgit_core::Error> {
            ObjectId::from_hex(format!("{n:040x}").as_bytes())
        }
        fn measure(commits: usize, width: usize) -> Result<usize, rgit_core::Error> {
            let mut graph = Graph::default();
            let tips = (1..=width).map(id).collect::<Result<Vec<_>, _>>()?;
            graph.advance(id(0)?, &tips);
            for i in width + 1..=width + commits {
                graph.advance(id(i - width)?, &[id(i)?]);
            }
            assert_eq!(graph.lanes.len(), width);
            Ok(graph.work)
        }
        for width in [2, 8, 32] {
            let startup = measure(0, width)?;
            let work = measure(128, width)? - startup;
            assert!(work <= 128 * 6 * width);
            assert_eq!(measure(256, width)? - startup, 2 * work);
            assert_eq!(measure(512, width)? - startup, 4 * work);
        }
        Ok(())
    }
}
