//! Lazily determinized search over a whole buffer of lines.
//!
//! Each reached set of NFA states becomes one table row, computed when it
//! is first needed. A newline ends the line and restarts the search, so the
//! scan costs one lookup per byte however many states the pattern has. Rows
//! are bounded. A pattern that keeps replacing them is left to the NFA.

use std::collections::HashMap;

use super::{
    Error, charge,
    extended::{Regex, State},
};

/// Table entries, and rows, held before starting over.
const MAX_ENTRIES: usize = 1 << 18;
const MAX_ROWS: usize = 1024;
const MAX_RESETS: usize = 16;

// Larger than every row offset.
const SPECIAL: u32 = u32::MAX - 1;
const MATCH: u32 = u32::MAX - 1;
const UNKNOWN: u32 = u32::MAX;

/// NFA states which wait for a byte or for the end of the line.
#[derive(Clone, Eq, Hash, PartialEq)]
struct Set {
    states: Box<[u32]>,
    line_start: bool,
    /// The pattern is complete, whatever follows.
    accepts: bool,
}

struct Row {
    set: Set,
    accepts_at_end: bool,
}

/// The pattern needs more rows than the table may hold.
pub(super) struct Exhausted;

pub(super) struct Dfa {
    classes: [u8; 256],
    width: usize,
    /// Match only from the starting offset, and report how far.
    anchored: bool,
    table: Vec<u32>,
    rows: Vec<Row>,
    ids: HashMap<Set, u32>,
    /// Initial rows within a line and at its start.
    starts: [Option<u32>; 2],
    seen: Vec<bool>,
    resets: usize,
}

impl Dfa {
    pub(super) fn new(regex: &Regex, anchored: bool) -> Self {
        // Bytes no atom distinguishes share a column. Newline has its own.
        let mut classes = [0u8; 256];
        let mut width = 1usize;
        let mut split = |accepts: &dyn Fn(u8) -> bool| {
            let mut renamed = HashMap::new();
            for (byte, class) in (0..=u8::MAX).zip(&mut classes) {
                let next = renamed.len() as u8;
                *class = *renamed.entry((*class, accepts(byte))).or_insert(next);
            }
            width = renamed.len();
        };
        split(&|byte| byte == b'\n');
        for state in &regex.states {
            if let State::Byte(atom, _) = state {
                split(&|byte| atom.accepts(byte));
            }
        }
        Self {
            classes,
            width,
            anchored,
            table: Vec::new(),
            rows: Vec::new(),
            ids: HashMap::new(),
            starts: [None; 2],
            seen: vec![false; regex.states.len()],
            resets: 0,
        }
    }

    /// Follow zero-width edges. Whether the pattern is complete is reported
    /// separately from the states that remain.
    fn close(
        &mut self,
        regex: &Regex,
        mut pending: Vec<u32>,
        line_start: bool,
        line_end: bool,
        budget: &mut usize,
    ) -> Result<(Vec<u32>, bool), Error> {
        self.seen.fill(false);
        let mut waiting = Vec::new();
        let mut accepts = false;
        while let Some(index) = pending.pop() {
            if std::mem::replace(&mut self.seen[index as usize], true) {
                continue;
            }
            charge(budget, 1)?;
            match &regex.states[index as usize] {
                State::Accept => accepts = true,
                State::Branch(left, right) => pending.extend([*left as u32, *right as u32]),
                State::Start(next) if line_start => pending.push(*next as u32),
                State::End(next) if line_end => pending.push(*next as u32),
                State::Start(_) => {}
                State::Byte(..) | State::End(_) => waiting.push(index),
            }
        }
        waiting.sort_unstable();
        Ok((waiting, accepts))
    }

    fn row(
        &mut self,
        regex: &Regex,
        seeds: Vec<u32>,
        line_start: bool,
        budget: &mut usize,
    ) -> Result<Option<u32>, Error> {
        charge(budget, regex.states.len() / 8 + 1)?;
        let (states, accepts) = self.close(regex, seeds, line_start, false, budget)?;
        let set = Set {
            states: states.into(),
            line_start,
            accepts,
        };
        if let Some(&id) = self.ids.get(&set) {
            return Ok(Some(id));
        }
        if self.rows.len() >= MAX_ROWS.min(MAX_ENTRIES / self.width) {
            return Ok(None);
        }
        let ends = set
            .states
            .iter()
            .filter(|&&i| matches!(regex.states[i as usize], State::End(_)))
            .copied()
            .collect::<Vec<_>>();
        let accepts_at_end =
            accepts || (!ends.is_empty() && self.close(regex, ends, line_start, true, budget)?.1);
        let id = self.table.len() as u32;
        self.table.resize(self.table.len() + self.width, UNKNOWN);
        self.rows.push(Row {
            set: set.clone(),
            accepts_at_end,
        });
        self.ids.insert(set, id);
        Ok(Some(id))
    }

    fn start(
        &mut self,
        regex: &Regex,
        line_start: bool,
        budget: &mut usize,
    ) -> Result<Result<u32, Exhausted>, Error> {
        if let Some(id) = self.starts[usize::from(line_start)] {
            return Ok(Ok(id));
        }
        let seeds = vec![regex.start as u32];
        let mut row = self.row(regex, seeds.clone(), line_start, budget)?;
        if row.is_none() && self.reset() {
            row = self.row(regex, seeds, line_start, budget)?;
        }
        self.starts[usize::from(line_start)] = row;
        Ok(row.ok_or(Exhausted))
    }

    fn reset(&mut self) -> bool {
        self.resets += 1;
        self.table.clear();
        self.rows.clear();
        self.ids.clear();
        self.starts = [None; 2];
        self.resets <= MAX_RESETS
    }

    /// Where `from` leads on `byte`. Fills the table unless it is full.
    fn advance(
        &mut self,
        regex: &Regex,
        from: u32,
        byte: u8,
        budget: &mut usize,
    ) -> Result<Result<u32, Exhausted>, Error> {
        let mut seeds = Vec::new();
        for &index in &self.rows[from as usize / self.width].set.states {
            if let State::Byte(atom, next) = &regex.states[index as usize]
                && atom.accepts(byte)
            {
                seeds.push(*next as u32);
            }
        }
        if !self.anchored {
            seeds.push(regex.start as u32);
        }
        charge(budget, seeds.len())?;
        let id = match self.row(regex, seeds.clone(), false, budget)? {
            Some(id) => id,
            None => {
                // The old row is gone, so there is no entry to fill in.
                if !self.reset() {
                    return Ok(Err(Exhausted));
                }
                let row = self.row(regex, seeds, false, budget)?;
                return Ok(row.ok_or(Exhausted));
            }
        };
        self.table[from as usize + usize::from(self.classes[usize::from(byte)])] =
            if !self.anchored && self.rows[id as usize / self.width].set.accepts {
                MATCH
            } else {
                id
            };
        Ok(Ok(id))
    }

    /// An offset in, or at the end of, the first matching line which starts
    /// at or after `from`. `from` must be the start of a line.
    pub(super) fn find(
        &mut self,
        regex: &Regex,
        data: &[u8],
        from: usize,
        budget: &mut usize,
    ) -> Result<Result<Option<usize>, Exhausted>, Error> {
        if from >= data.len() {
            return Ok(Ok(None));
        }
        let Ok(mut state) = self.start(regex, true, budget)? else {
            return Ok(Err(Exhausted));
        };
        if self.rows[state as usize / self.width].set.accepts {
            return Ok(Ok(Some(from)));
        }
        let mut at = from;
        while let Some(&byte) = data.get(at) {
            let class = usize::from(self.classes[usize::from(byte)]);
            let next = self.table[state as usize + class];
            if next < SPECIAL {
                state = next;
                at += 1;
                continue;
            }
            if next == MATCH {
                return Ok(Ok(Some(at)));
            }
            if byte == b'\n' {
                if self.rows[state as usize / self.width].accepts_at_end {
                    self.table[state as usize + class] = MATCH;
                    return Ok(Ok(Some(at)));
                }
                let entry = state as usize + class;
                let resets = self.resets;
                let Ok(start) = self.start(regex, true, budget)? else {
                    return Ok(Err(Exhausted));
                };
                if resets == self.resets {
                    self.table[entry] = start;
                }
                state = start;
            } else {
                let Ok(next) = self.advance(regex, state, byte, budget)? else {
                    return Ok(Err(Exhausted));
                };
                if self.rows[next as usize / self.width].set.accepts {
                    return Ok(Ok(Some(at)));
                }
                state = next;
            }
            at += 1;
        }
        let open = data.last() != Some(&b'\n');
        let ends = open && self.rows[state as usize / self.width].accepts_at_end;
        Ok(Ok(ends.then_some(at)))
    }

    /// The end of the longest match starting exactly at `from` in one line.
    pub(super) fn longest(
        &mut self,
        regex: &Regex,
        line: &[u8],
        from: usize,
        budget: &mut usize,
    ) -> Result<Result<Option<usize>, Exhausted>, Error> {
        let Ok(mut state) = self.start(regex, from == 0, budget)? else {
            return Ok(Err(Exhausted));
        };
        let mut best = None;
        let mut at = from;
        loop {
            let row = &self.rows[state as usize / self.width];
            if row.set.accepts || (at == line.len() && row.accepts_at_end) {
                best = Some(at);
            }
            if at == line.len() || row.set.states.is_empty() {
                charge(budget, at - from + 1)?;
                return Ok(Ok(best));
            }
            let byte = line[at];
            let next = self.table[state as usize + usize::from(self.classes[usize::from(byte)])];
            state = if next == UNKNOWN {
                match self.advance(regex, state, byte, budget)? {
                    Ok(next) => next,
                    Err(exhausted) => return Ok(Err(exhausted)),
                }
            } else {
                next
            };
            at += 1;
        }
    }
}
