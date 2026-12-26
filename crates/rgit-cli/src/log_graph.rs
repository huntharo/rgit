//! ASCII layout of the active parent lanes for topologically ordered commits.
//!
//! A lane sits at an even cell of a row, and an edge between two lanes
//! passes through the odd cell between them. The rules were derived from
//! drawings that C Git prints for generated histories.

use std::collections::{HashMap, HashSet};

use rgit_core::ObjectId;

#[derive(Default)]
pub(crate) struct Graph {
    lanes: Vec<ObjectId>,
    /// Lanes that the last row moved to the left.
    left: HashSet<ObjectId>,
    /// Lanes that the last row moved to the right.
    right: HashSet<ObjectId>,
    /// Lanes right of a merge commit whose edges are in the last row.
    merged: HashSet<ObjectId>,
    #[cfg(test)]
    work: usize,
}

pub(crate) struct Row {
    /// The lanes before this commit, as wide as its own rows.
    pub(crate) above: Vec<u8>,
    /// Rows that make room for an octopus merge before its commit.
    pub(crate) expand: Vec<Vec<u8>>,
    pub(crate) commit: Vec<u8>,
    /// The edges of a merge, and then the lanes that move together.
    pub(crate) transitions: Vec<Vec<u8>>,
    pub(crate) padding: Vec<u8>,
}

struct Edge {
    lane: ObjectId,
    cell: usize,
    target: usize,
}

impl Graph {
    pub(crate) fn advance(&mut self, id: ObjectId, parents: &[ObjectId]) -> Row {
        let mut lanes = std::mem::take(&mut self.lanes);
        let waiting = lanes.len();
        let column = lanes
            .iter()
            .position(|lane| *lane == id)
            .unwrap_or_else(|| {
                lanes.push(id);
                lanes.len() - 1
            });
        let after = &lanes[column + 1..];
        let merge = parents.len() > 1;
        // A first parent in a lane to the left takes no lane here, and
        // neither does a last parent in the next lane to the right.
        let to_left = merge && lanes[..column].contains(&parents[0]);
        let arms = &parents[usize::from(to_left)..];
        let to_right = arms.len() > 1 && arms.last() == after.first();
        let placed = &arms[..arms.len() - usize::from(to_right)];

        let slots: Vec<_> = lanes[..column]
            .iter()
            .chain(placed)
            .map(|lane| Some(*lane))
            // A root leaves an empty slot in the old picture.
            .chain(parents.is_empty().then_some(None))
            .chain(after.iter().map(|lane| Some(*lane)))
            .collect();
        let mut positions = HashMap::with_capacity(slots.len());
        for lane in slots.iter().flatten() {
            if !positions.contains_key(lane) {
                positions.insert(*lane, positions.len());
                self.lanes.push(*lane);
            }
        }
        let width = lanes.len().max(slots.len());

        // Two arms fit below the commit. Room for more is made above it.
        let above = if after.is_empty() {
            0
        } else {
            arms.len().saturating_sub(2)
        };
        let below = usize::from(arms.len() > 1 && !to_right);
        let mut expand = Vec::with_capacity(2 * above);
        for step in 0..2 * above {
            let mut row = lane_markers(column + 1, width);
            for (slot, lane) in after.iter().enumerate() {
                let still = step == 0 && !self.right.contains(lane) && !self.merged.contains(lane);
                row[2 * (column + 1 + slot) + step] = if still { b'|' } else { b'\\' };
            }
            expand.push(row);
        }
        if above > 0 {
            self.left.clear();
            self.right.extend(after);
        }

        let mut commit = lane_markers(column, width);
        commit[2 * column] = b'*';
        if arms.len() > 2 {
            let end = 2 * (column + arms.len() - 2);
            commit[2 * column + 1..end].fill(b'-');
            commit[end] = b'.';
        }
        for (slot, lane) in after.iter().enumerate() {
            // A lane that moves both before and after this row stays oblique.
            let now = column + 1 + slot + above;
            let next = now + below;
            commit[2 * now] = if below > 0 && self.right.contains(lane) {
                b'\\'
            } else if below == 0 && positions[lane] < next && self.left.contains(lane) {
                b'/'
            } else {
                b'|'
            };
        }

        self.left.clear();
        self.right.clear();
        self.merged.clear();
        let mut transitions = Vec::new();
        let mut edges: Vec<_> = slots
            .iter()
            .enumerate()
            .filter_map(|(slot, lane)| {
                lane.map(|lane| Edge {
                    lane,
                    cell: 2 * slot,
                    target: 2 * positions[&lane],
                })
            })
            .collect();
        if merge {
            let mut row = lane_markers(column + 1, width);
            for arm in 1..arms.len() {
                row[2 * (column + arm) - 1] = b'\\';
            }
            for slot in 0..after.len() {
                let cell = 2 * (column + 1 + slot + above);
                if below > 0 {
                    row[cell + 1] = b'\\';
                } else {
                    row[cell] = b'|';
                }
            }
            if to_left {
                let mut cell = 2 * column - 1;
                let target = 2 * positions[&parents[0]];
                row[cell] = b'/';
                if cell > target + 3 {
                    run(&mut row, target + 3, cell);
                    cell = target + 3;
                }
                // Between the lanes before this commit and its other arms.
                let edge = Edge {
                    lane: parents[0],
                    cell,
                    target,
                };
                edges.insert(edges.partition_point(|e| e.cell < cell), edge);
            }
            if below > 0 {
                self.right.extend(after);
            }
            self.right.extend(placed.iter().skip(1));
            self.merged.extend(after);
            transitions.push(row);
        }
        while edges.iter().any(|edge| edge.cell > edge.target + 1) {
            #[cfg(test)]
            {
                self.work += width;
            }
            self.right.clear();
            self.merged.clear();
            let row = self.collapse(&mut edges, width);
            transitions.push(row);
        }
        #[cfg(test)]
        {
            self.work += lanes.len() + parents.len() + slots.len() + self.lanes.len() + width;
        }
        Row {
            above: lane_markers(waiting, width),
            expand,
            commit,
            transitions,
            padding: lane_markers(self.lanes.len(), width),
        }
    }

    /// Move every edge one step to the left. The leftmost one that is still
    /// far away covers the distance in one horizontal run.
    fn collapse(&mut self, edges: &mut Vec<Edge>, width: usize) -> Vec<u8> {
        self.left.clear();
        let mut row = vec![b' '; 2 * width];
        let mut cells = vec![None; 2 * width];
        for edge in edges.iter().filter(|edge| edge.cell == edge.target) {
            cells[edge.cell] = Some(edge.lane);
            row[edge.cell] = b'|';
        }
        let mut first = true;
        edges.retain_mut(|edge| {
            if edge.cell == edge.target {
                return true;
            }
            let mut cell = edge.cell - 1;
            if cells[cell].is_some_and(|lane| lane != edge.lane) {
                cell = cell.saturating_sub(1).max(edge.target);
            }
            if cells[cell] == Some(edge.lane) {
                return false;
            }
            edge.cell = cell;
            cells[cell] = Some(edge.lane);
            if cell == edge.target {
                row[cell] = b'|';
                return true;
            }
            row[cell] = b'/';
            self.left.insert(edge.lane);
            if first && cell > edge.target + 3 {
                run(&mut row, edge.target + 3, cell);
                edge.cell = edge.target + 3;
            }
            first = false;
            true
        });
        row
    }
}

/// Draw a horizontal run through the empty cells from `start` to `end`.
fn run(row: &mut [u8], start: usize, end: usize) {
    for cell in &mut row[start..end] {
        if *cell == b' ' {
            *cell = b'_';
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
