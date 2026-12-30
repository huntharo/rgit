//! Bounded Thompson NFA for byte-oriented extended regular expressions.

use std::{collections::BinaryHeap, ops::Range};

use super::{Atom, Error, charge, parse_class, platform_escape, word_end, word_start};

const MAX_PATTERN: usize = 4096;
const MAX_DEPTH: usize = 64;
const MAX_STATES: usize = 8192;

fn invalid() -> Error {
    Error::UnsupportedCapability("invalid or unsupported extended grep expression")
}

fn basic_invalid() -> Error {
    Error::UnsupportedCapability("invalid or unsupported basic grep expression")
}

enum Expr {
    Atom(Atom),
    Start,
    End,
    Sequence(Vec<Self>),
    Alternatives(Vec<Self>),
    Repeat(Box<Self>, usize, Option<usize>),
}

struct Parser<'a> {
    input: &'a [u8],
    fold: bool,
}

impl Parser<'_> {
    fn normalize(&self, byte: u8) -> u8 {
        if self.fold {
            byte.to_ascii_lowercase()
        } else {
            byte
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.input.first() == Some(&byte) {
            self.input = &self.input[1..];
            true
        } else {
            false
        }
    }

    fn expression(&mut self, depth: usize) -> Result<Expr, Error> {
        if depth > MAX_DEPTH {
            return Err(invalid());
        }
        let mut alternatives = vec![self.sequence(depth)?];
        while self.eat(b'|') {
            alternatives.push(self.sequence(depth)?);
        }
        Ok(Expr::Alternatives(alternatives))
    }

    fn sequence(&mut self, depth: usize) -> Result<Expr, Error> {
        let mut sequence = Vec::new();
        while let Some((&byte, rest)) = self.input.split_first() {
            if matches!(byte, b')' | b'|') {
                break;
            }
            self.input = rest;
            let term = match byte {
                b'(' => {
                    let group = self.expression(depth + 1)?;
                    if !self.eat(b')') {
                        return Err(invalid());
                    }
                    group
                }
                b'.' => Expr::Atom(Atom::Any),
                b'^' => Expr::Start,
                b'$' => Expr::End,
                b'[' => {
                    let fold = self.fold;
                    let negated = self.input.starts_with(b"^");
                    let mut atom = parse_class(&mut self.input, |byte| {
                        if fold {
                            byte.to_ascii_lowercase()
                        } else {
                            byte
                        }
                    })?;
                    if negated && let Atom::Class(members) = &mut atom {
                        members[usize::from(b'\n')] = false;
                    }
                    Expr::Atom(atom)
                }
                b'\\' => {
                    let (&escaped, rest) = self.input.split_first().ok_or_else(invalid)?;
                    self.input = rest;
                    let atom = match escaped {
                        // macOS Git does not use GNU ERE escape semantics.
                        // Let platform_escape refuse these ambiguous forms there.
                        #[cfg(not(target_os = "macos"))]
                        b's' | b'S' | b'w' | b'W' => {
                            let negate = escaped.is_ascii_uppercase();
                            let space = escaped.eq_ignore_ascii_case(&b's');
                            Atom::Class(Box::new(std::array::from_fn(|i| {
                                let byte = i as u8;
                                let member = if space {
                                    byte.is_ascii_whitespace() || byte == 0x0b
                                } else {
                                    super::word(byte)
                                };
                                member != negate
                            })))
                        }
                        // POSIX ERE as used by Git on Linux treats these
                        // as escaped literals. Digit classes use [[:digit:]].
                        #[cfg(not(target_os = "macos"))]
                        b'd' | b'D' => Atom::Byte(self.normalize(escaped)),
                        _ if platform_escape(escaped) => return Err(invalid()),
                        _ => Atom::Byte(self.normalize(escaped)),
                    };
                    Expr::Atom(atom)
                }
                b'*' | b'+' | b'?' | b'{' => return Err(invalid()),
                _ => Expr::Atom(Atom::Byte(self.normalize(byte))),
            };
            sequence.push(self.quantified(term)?);
        }
        Ok(Expr::Sequence(sequence))
    }

    fn quantified(&mut self, term: Expr) -> Result<Expr, Error> {
        let (min, max) = if self.eat(b'*') {
            (0, None)
        } else if self.eat(b'+') {
            (1, None)
        } else if self.eat(b'?') {
            (0, Some(1))
        } else if self.eat(b'{') {
            let min = self.number()?.ok_or_else(invalid)?;
            let max = if self.eat(b',') {
                self.number()?
            } else {
                Some(min)
            };
            if !self.eat(b'}') || max.is_some_and(|max| max < min) {
                return Err(invalid());
            }
            (min, max)
        } else {
            return Ok(term);
        };
        if matches!(term, Expr::Start | Expr::End) {
            return Err(invalid());
        }
        Ok(Expr::Repeat(Box::new(term), min, max))
    }

    fn number(&mut self) -> Result<Option<usize>, Error> {
        let mut n = None;
        while let Some((&digit @ b'0'..=b'9', rest)) = self.input.split_first() {
            let next = n.unwrap_or(0) * 10 + usize::from(digit - b'0');
            if next > MAX_STATES {
                return Err(invalid());
            }
            n = Some(next);
            self.input = rest;
        }
        Ok(n)
    }
}

struct BasicParser<'a> {
    input: &'a [u8],
    fold: bool,
}

impl BasicParser<'_> {
    fn normalize(&self, byte: u8) -> u8 {
        if self.fold {
            byte.to_ascii_lowercase()
        } else {
            byte
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.input.first() == Some(&byte) {
            self.input = &self.input[1..];
            true
        } else {
            false
        }
    }

    fn eat_bytes(&mut self, prefix: &[u8]) -> bool {
        if let Some(rest) = self.input.strip_prefix(prefix) {
            self.input = rest;
            true
        } else {
            false
        }
    }

    fn expression(&mut self, depth: usize, in_group: bool) -> Result<Expr, Error> {
        if depth > MAX_DEPTH {
            return Err(basic_invalid());
        }
        let mut alternatives = vec![self.sequence(depth, in_group)?];
        while self.eat_bytes(b"\\|") {
            alternatives.push(self.sequence(depth, in_group)?);
        }
        Ok(Expr::Alternatives(alternatives))
    }

    fn sequence(&mut self, depth: usize, in_group: bool) -> Result<Expr, Error> {
        let mut sequence = Vec::new();
        while let Some((&byte, rest)) = self.input.split_first() {
            if self.input.starts_with(b"\\|") {
                break;
            }
            if self.input.starts_with(b"\\)") {
                if in_group {
                    break;
                }
                return Err(basic_invalid());
            }
            self.input = rest;
            let at_start = sequence.is_empty();
            let after_start = at_start || matches!(sequence.as_slice(), [Expr::Start]);
            let term = match byte {
                b'^' if at_start => Expr::Start,
                b'$' if rest.is_empty()
                    || rest.starts_with(b"\\|")
                    || (in_group && rest.starts_with(b"\\)")) =>
                {
                    Expr::End
                }
                b'.' => Expr::Atom(Atom::Any),
                b'*' if after_start => Expr::Atom(Atom::Byte(b'*')),
                b'*' => return Err(basic_invalid()),
                b'[' => {
                    let fold = self.fold;
                    let negated = self.input.starts_with(b"^");
                    let mut atom = parse_class(&mut self.input, |byte| {
                        if fold {
                            byte.to_ascii_lowercase()
                        } else {
                            byte
                        }
                    })?;
                    if negated && let Atom::Class(members) = &mut atom {
                        members[usize::from(b'\n')] = false;
                    }
                    Expr::Atom(atom)
                }
                b'\\' => {
                    let (&escaped, rest) = self.input.split_first().ok_or_else(basic_invalid)?;
                    self.input = rest;
                    match escaped {
                        b'(' => {
                            let group = self.expression(depth + 1, true)?;
                            if !self.eat_bytes(b"\\)") {
                                return Err(basic_invalid());
                            }
                            group
                        }
                        b'+' | b'?' if after_start => Expr::Atom(Atom::Byte(escaped)),
                        b'+' | b'?' | b'{' | b'}' => return Err(basic_invalid()),
                        _ if platform_escape(escaped) => return Err(basic_invalid()),
                        _ => Expr::Atom(Atom::Byte(self.normalize(escaped))),
                    }
                }
                _ => Expr::Atom(Atom::Byte(self.normalize(byte))),
            };
            if matches!(term, Expr::Start | Expr::End) {
                sequence.push(term);
            } else {
                sequence.push(self.quantified(term)?);
            }
        }
        Ok(Expr::Sequence(sequence))
    }

    fn quantified(&mut self, term: Expr) -> Result<Expr, Error> {
        let (min, max) = if self.eat(b'*') {
            (0, None)
        } else if self.eat_bytes(b"\\+") {
            (1, None)
        } else if self.eat_bytes(b"\\?") {
            (0, Some(1))
        } else if self.eat_bytes(b"\\{") {
            let min = self.number()?.ok_or_else(basic_invalid)?;
            let max = if self.eat(b',') {
                self.number()?
            } else {
                Some(min)
            };
            if !self.eat_bytes(b"\\}") || max.is_some_and(|max| max < min) {
                return Err(basic_invalid());
            }
            (min, max)
        } else {
            return Ok(term);
        };
        Ok(Expr::Repeat(Box::new(term), min, max))
    }

    fn number(&mut self) -> Result<Option<usize>, Error> {
        let mut n = None;
        while let Some((&digit @ b'0'..=b'9', rest)) = self.input.split_first() {
            let next = n.unwrap_or(0) * 10 + usize::from(digit - b'0');
            if next > MAX_STATES {
                return Err(basic_invalid());
            }
            n = Some(next);
            self.input = rest;
        }
        Ok(n)
    }
}

pub(super) enum State {
    Accept,
    Byte(Atom, usize),
    Branch(usize, usize),
    Start(usize),
    End(usize),
}

#[derive(Clone, Copy)]
enum Condition {
    Always,
    Start,
    End,
}

/// A word-diff expression compiled once per patch. Compute the longest
/// endpoint at each start in one reverse pass, then select disjoint words.
pub struct WordRegex {
    regex: Regex,
    utf8: bool,
    scalar: bool,
    work: usize,
}

impl WordRegex {
    pub fn compile(raw: &[u8], utf8: bool) -> Result<Self, Error> {
        // Darwin Git rejects an empty ERE. Git on Linux and Windows
        // accepts it, producing only zero-width matches (no words).
        if cfg!(target_vendor = "apple") && raw.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            regex: Regex::compile(raw, false)?,
            utf8,
            scalar: utf8 && raw == b".",
            work: super::FILE_LIMIT,
        })
    }

    /// Number of NFA transitions charged to this patch.
    #[doc(hidden)]
    pub fn work(&self) -> usize {
        super::FILE_LIMIT - self.work
    }

    pub(crate) fn ranges(&mut self, text: &[u8]) -> Result<Vec<Range<usize>>, Error> {
        if self.scalar
            && let Ok(s) = std::str::from_utf8(text)
        {
            return Ok(s
                .char_indices()
                .filter(|&(_, c)| c != '\n')
                .map(|(i, c)| i..i + c.len_utf8())
                .collect());
        }
        let mut ranges = Vec::new();
        let mut ends = Vec::new();
        let mut base = 0;
        for line in text.split(|&b| b == b'\n') {
            // The transition budget also bounds line length below u32::MAX.
            if !line.is_empty() {
                charge(
                    &mut self.work,
                    self.regex.states.len().saturating_mul(line.len()),
                )?;
                ends.clear();
                ends.resize(line.len(), 0u32);
                let utf8 = self.utf8.then(|| std::str::from_utf8(line).ok()).flatten();
                self.regex
                    .visit_longest(line, &mut self.work, utf8, |start, end| {
                        ends[start] = end as u32;
                        false
                    })?;
                let mut at = 0;
                while at < ends.len() {
                    let end = ends[at] as usize;
                    if end > at {
                        ranges.push(base + at..base + end);
                        at = end;
                    } else {
                        at += 1;
                    }
                }
            }
            base += line.len() + 1;
        }
        Ok(ranges)
    }
}

pub(crate) struct Regex {
    pub(super) states: Vec<State>,
    pub(super) start: usize,
    /// Every match contains one of these. Empty if nothing useful is known.
    pub(super) literals: Vec<bstr::Finder<'static>>,
    /// Finding one of `literals` anywhere is a match.
    pub(super) complete: bool,
    /// The single string matched, if the pattern is an unanchored literal.
    pub(super) exact: Option<Vec<u8>>,
    reverse: Vec<Vec<(usize, Condition)>>,
}

impl Expr {
    // Bound the history dialect without distributing groups into basic
    // patterns. Assertions must stay at their original NFA positions.
    fn history_choices(&self) -> Result<usize, Error> {
        let choices = match self {
            Self::Atom(_) | Self::Start | Self::End => 1,
            Self::Sequence(terms) => terms.iter().try_fold(1usize, |n, term| {
                term.history_choices().map(|m| n.saturating_mul(m))
            })?,
            Self::Alternatives(branches) => branches.iter().try_fold(0usize, |n, branch| {
                branch.history_choices().map(|m| n.saturating_add(m))
            })?,
            Self::Repeat(inner, min, max) => match inner.as_ref() {
                Self::Atom(_) => max.map_or(1, |hi| (hi - min).saturating_add(1)),
                group if *min == 0 && *max == Some(1) => group.history_choices()? + 1,
                _ => return Err(Error::UnsupportedCapability("repeated history group")),
            },
        };
        if choices > 128 {
            return Err(Error::UnsupportedCapability(
                "too many extended history alternatives",
            ));
        }
        Ok(choices)
    }
}

impl Regex {
    pub(crate) fn compile(raw: &[u8], fold: bool) -> Result<Self, Error> {
        Self::new(&Self::parse(raw, fold)?)
    }

    pub(crate) fn compile_basic(raw: &[u8], fold: bool) -> Result<Self, Error> {
        if raw.len() > MAX_PATTERN {
            return Err(basic_invalid());
        }
        let mut parser = BasicParser { input: raw, fold };
        let expr = parser.expression(0, false)?;
        if !parser.input.is_empty() {
            return Err(basic_invalid());
        }
        Self::new(&expr)
    }

    pub(crate) fn compile_history(
        raw: &[u8],
        fold: bool,
        allow_choices: bool,
    ) -> Result<Self, Error> {
        let expr = Self::parse(raw, fold)?;
        if expr.history_choices()? > 1 && !allow_choices {
            return Err(Error::UnsupportedCapability(
                "multiple --all-match patterns with extended alternatives",
            ));
        }
        Self::new(&expr)
    }

    fn parse(raw: &[u8], fold: bool) -> Result<Expr, Error> {
        if raw.len() > MAX_PATTERN {
            return Err(invalid());
        }
        let mut parser = Parser { input: raw, fold };
        let expr = parser.expression(0)?;
        if !parser.input.is_empty() {
            return Err(invalid());
        }
        Ok(expr)
    }

    pub(super) fn from_basic(
        start: bool,
        end: bool,
        atoms: Vec<(Atom, bool)>,
    ) -> Result<Self, Error> {
        let terms = atoms.into_iter().map(|(atom, star)| {
            let term = Expr::Atom(atom);
            if star {
                Expr::Repeat(Box::new(term), 0, None)
            } else {
                term
            }
        });
        let start = start.then_some(Expr::Start);
        let end = end.then_some(Expr::End);
        Self::new(&Expr::Sequence(
            start.into_iter().chain(terms).chain(end).collect(),
        ))
    }

    fn new(expr: &Expr) -> Result<Self, Error> {
        let mut states = vec![State::Accept];
        let mut expansion_budget = MAX_STATES;
        let start = emit(expr, 0, &mut states, &mut expansion_budget)?;
        let mut reverse = vec![Vec::new(); states.len()];
        for (index, state) in states.iter().enumerate() {
            match *state {
                State::Branch(left, right) => {
                    reverse[left].push((index, Condition::Always));
                    reverse[right].push((index, Condition::Always));
                }
                State::Start(next) => reverse[next].push((index, Condition::Start)),
                State::End(next) => reverse[next].push((index, Condition::End)),
                State::Accept | State::Byte(_, _) => {}
            }
        }
        let found = literals(expr);
        let anchored = states
            .iter()
            .any(|state| matches!(state, State::Start(_) | State::End(_)));
        let exact = match found.exact.as_deref() {
            Some([only]) if !anchored && !only.is_empty() => Some(only.clone()),
            _ => None,
        };
        let complete = !anchored && found.exact.is_some();
        let literals = found
            .required()
            .filter(|set| shortest(set) >= MIN_LITERAL)
            .unwrap_or_default()
            .iter()
            .map(|literal| bstr::Finder::new(literal).into_owned())
            .collect();
        Ok(Self {
            states,
            start,
            literals,
            complete,
            exact,
            reverse,
        })
    }

    pub(super) fn matches(
        &self,
        line: &[u8],
        seen: &mut Vec<bool>,
        budget: &mut usize,
        word: bool,
    ) -> Result<bool, Error> {
        charge(budget, self.states.len().saturating_mul(line.len() + 1))?;
        if word {
            return self.longest_word_match(line, budget);
        }
        seen.resize(self.states.len(), false);
        let mut pending = Vec::new();
        let mut next = Vec::new();
        for offset in 0..=line.len() {
            seen.fill(false);
            pending.push(self.start);
            let byte = line.get(offset).copied();
            if self.step(&mut pending, &mut next, seen, offset, byte) {
                return Ok(true);
            }
            std::mem::swap(&mut pending, &mut next);
        }
        Ok(false)
    }

    fn step(
        &self,
        pending: &mut Vec<usize>,
        next: &mut Vec<usize>,
        seen: &mut [bool],
        offset: usize,
        byte: Option<u8>,
    ) -> bool {
        while let Some(index) = pending.pop() {
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            match &self.states[index] {
                State::Accept => return true,
                State::Branch(left, right) => {
                    pending.push(*left);
                    pending.push(*right);
                }
                State::Byte(atom, dest) if byte.is_some_and(|byte| atom.accepts(byte)) => {
                    next.push(*dest)
                }
                State::Start(dest) if offset == 0 => pending.push(*dest),
                State::End(dest) if byte.is_none() => pending.push(*dest),
                State::Byte(_, _) | State::Start(_) | State::End(_) => {}
            }
        }
        false
    }

    pub(super) fn longest_word_match(
        &self,
        line: &[u8],
        budget: &mut usize,
    ) -> Result<bool, Error> {
        self.visit_longest(line, budget, None, |start, end| {
            word_start(line, start) && word_end(line, end)
        })
    }

    // Work backwards so overlapping matches share their suffixes. Visit
    // only nonempty matches and stop early if the caller has its answer.
    fn visit_longest(
        &self,
        line: &[u8],
        budget: &mut usize,
        utf8: Option<&str>,
        mut visit: impl FnMut(usize, usize) -> bool,
    ) -> Result<bool, Error> {
        let mut at = vec![None; self.states.len()];
        let mut after = at.clone();
        let mut scalar_after = Vec::new();
        let mut pending = BinaryHeap::new();
        for start in (0..=line.len()).rev() {
            at.fill(None);
            let boundary = utf8.is_none_or(|s| s.is_char_boundary(start));
            if boundary {
                pending.push((start, 0));
            }
            if let Some(&byte) = line.get(start) {
                // Literals are compiled as byte sequences. A wildcard or
                // class consumes a whole character in a UTF-8 word diff.
                if !boundary && utf8.is_some_and(|s| s.is_char_boundary(start + 1)) {
                    scalar_after.clone_from(&after);
                }
                for (slot, state) in self.states.iter().enumerate() {
                    let State::Byte(atom, dest) = state else {
                        continue;
                    };
                    let suffix =
                        if utf8.is_some() && !byte.is_ascii() && !matches!(atom, Atom::Byte(_)) {
                            if !boundary {
                                continue;
                            }
                            &scalar_after
                        } else {
                            &after
                        };
                    if let Some(end) = suffix[*dest]
                        && atom.accepts(byte)
                    {
                        pending.push((end, slot));
                    }
                }
            }
            while let Some((end, slot)) = pending.pop() {
                charge(budget, 1)?;
                if at[slot].is_some() {
                    continue;
                }
                // Larger endpoints are visited first, including through
                // zero-width cycles. Each state is finalized once per byte.
                at[slot] = Some(end);
                for &(from, condition) in &self.reverse[slot] {
                    let enabled = match condition {
                        Condition::Always => true,
                        Condition::Start => start == 0,
                        Condition::End => start == line.len(),
                    };
                    if enabled && at[from].is_none() {
                        pending.push((end, from));
                    }
                }
            }
            if boundary && at[self.start].is_some_and(|end| end > start && visit(start, end)) {
                return Ok(true);
            }
            std::mem::swap(&mut at, &mut after);
        }
        Ok(false)
    }
    /// Nonoverlapping matches, with line anchors in the whole blob. A
    /// zero-width match advances one byte so it cannot match itself again.
    pub(crate) fn count(&self, bytes: &[u8], fold: bool, work: &mut usize) -> Result<usize, Error> {
        let mut scratch = Scratch::default();
        let mut start = 0;
        let mut count = 0;
        while start < bytes.len() {
            let Some(range) = self.find(bytes, start, fold, work, &mut scratch)? else {
                break;
            };
            count += 1;
            start = range.end.max(range.start + 1);
        }
        Ok(count)
    }

    pub(super) fn find(
        &self,
        bytes: &[u8],
        start: usize,
        fold: bool,
        work: &mut usize,
        scratch: &mut Scratch,
    ) -> Result<Option<Range<usize>>, Error> {
        let Scratch {
            active,
            next,
            seen,
            generation,
        } = scratch;
        active.clear();
        next.clear();
        seen.resize(self.states.len(), (0, usize::MAX));
        let mut best: Option<Range<usize>> = None;
        for pos in start..=bytes.len() {
            if best.is_none() {
                active.push((self.start, pos));
            }
            *generation = generation.checked_add(1).ok_or_else(invalid)?;
            let byte = bytes.get(pos).copied();
            while let Some((state, begin)) = active.pop() {
                *work = work
                    .checked_sub(1)
                    .ok_or(Error::UnsupportedCapability("pickaxe regex work limit"))?;
                let (previous, origin) = seen[state];
                if (previous == *generation && begin >= origin)
                    || best.as_ref().is_some_and(|best| begin > best.start)
                {
                    continue;
                }
                seen[state] = (*generation, begin);
                match &self.states[state] {
                    State::Byte(atom, target) => {
                        if byte.is_some_and(|b| {
                            (!matches!(atom, Atom::Any) || b != b'\n')
                                && atom.accepts(if fold { b.to_ascii_lowercase() } else { b })
                        }) {
                            next.push((*target, begin));
                        }
                    }
                    State::Branch(a, b) => active.extend([(*a, begin), (*b, begin)]),
                    State::Start(target) if pos == 0 || bytes.get(pos - 1) == Some(&b'\n') => {
                        active.push((*target, begin));
                    }
                    State::End(target) if byte.is_none() || byte == Some(b'\n') => {
                        active.push((*target, begin));
                    }
                    State::Accept => best = Some(begin..pos),
                    State::Start(_) | State::End(_) => {}
                }
            }
            if let Some(matched) = &best
                && next.iter().all(|&(_, begin)| begin > matched.start)
            {
                break;
            }
            std::mem::swap(active, next);
            // Process the earliest origin first to avoid revisiting equivalent states.
            active.sort_unstable_by_key(|&(_, begin)| std::cmp::Reverse(begin));
        }
        Ok(best)
    }
}

#[derive(Default)]
pub(super) struct Scratch {
    active: Vec<(usize, usize)>,
    next: Vec<(usize, usize)>,
    seen: Vec<(usize, usize)>,
    generation: usize,
}

/// Strings shorter than this occur in too many lines to be worth finding.
const MIN_LITERAL: usize = 2;
const MAX_LITERALS: usize = 8;
const MAX_LITERAL: usize = 256;

/// `exact` lists every string an expression matches, anchors aside.
/// `required` is a set of which every match contains at least one.
#[derive(Default)]
struct Literals {
    exact: Option<Vec<Vec<u8>>>,
    required: Option<Vec<Vec<u8>>>,
}

impl Literals {
    fn exact(set: Vec<Vec<u8>>) -> Self {
        Self {
            exact: Some(set),
            required: None,
        }
    }

    fn required(&self) -> Option<&[Vec<u8>]> {
        self.exact.as_deref().or(self.required.as_deref())
    }
}

fn shortest(set: &[Vec<u8>]) -> usize {
    set.iter().map(Vec::len).min().unwrap_or(0)
}

fn literals(expression: &Expr) -> Literals {
    match expression {
        Expr::Atom(Atom::Any) => Literals::default(),
        // Lines never contain a newline, so do not look for one.
        Expr::Atom(Atom::Byte(b'\n')) => Literals::default(),
        Expr::Atom(Atom::Byte(byte)) => Literals::exact(vec![vec![*byte]]),
        Expr::Atom(Atom::Class(members)) => {
            let set = (0..=u8::MAX).filter(|&b| members[usize::from(b)]);
            let set: Vec<_> = set.take(MAX_LITERALS + 1).map(|b| vec![b]).collect();
            if set.is_empty() || set.len() > MAX_LITERALS || set.contains(&vec![b'\n']) {
                Literals::default()
            } else {
                Literals::exact(set)
            }
        }
        Expr::Start | Expr::End => Literals::exact(vec![Vec::new()]),
        Expr::Alternatives(parts) => {
            let parts: Vec<_> = parts.iter().map(literals).collect();
            let union = |sets: Option<Vec<&[Vec<u8>]>>| {
                let mut set = sets?.concat();
                set.sort_unstable();
                set.dedup();
                (set.len() <= MAX_LITERALS).then_some(set)
            };
            Literals {
                exact: union(parts.iter().map(|p| p.exact.as_deref()).collect()),
                required: union(parts.iter().map(Literals::required).collect()),
            }
        }
        Expr::Sequence(parts) => {
            let mut whole = true;
            let mut run = vec![Vec::new()];
            let mut best: Option<Vec<Vec<u8>>> = None;
            let mut offer = |set: &[Vec<u8>]| {
                let better = best
                    .as_ref()
                    .is_none_or(|best| (shortest(set), best.len()) > (shortest(best), set.len()));
                if better {
                    best = Some(set.to_vec());
                }
            };
            for part in parts {
                let part = literals(part);
                if let Some(next) = &part.exact {
                    let joined = run.len() * next.len();
                    let longest = |set: &[Vec<u8>]| set.iter().map(Vec::len).max().unwrap_or(0);
                    if joined <= MAX_LITERALS && longest(&run) + longest(next) <= MAX_LITERAL {
                        run = run
                            .iter()
                            .flat_map(|head| next.iter().map(|tail| [&head[..], tail].concat()))
                            .collect();
                        run.sort_unstable();
                        run.dedup();
                        continue;
                    }
                }
                whole = false;
                offer(&run);
                if let Some(set) = part.required() {
                    offer(set);
                }
                run = part.exact.unwrap_or_else(|| vec![Vec::new()]);
            }
            offer(&run);
            Literals {
                exact: whole.then_some(run),
                required: best,
            }
        }
        Expr::Repeat(term, min, max) => {
            let term = literals(term);
            match (*min, *max) {
                (1, Some(1)) => term,
                (0, Some(1)) => {
                    let exact = term.exact.filter(|set| set.len() < MAX_LITERALS);
                    exact.map_or_else(Literals::default, |mut set| {
                        set.push(Vec::new());
                        set.sort_unstable();
                        set.dedup();
                        Literals::exact(set)
                    })
                }
                (0, _) => Literals::default(),
                _ => Literals {
                    exact: None,
                    required: term.exact.or(term.required),
                },
            }
        }
    }
}

fn push(states: &mut Vec<State>, state: State) -> Result<usize, Error> {
    if states.len() == MAX_STATES {
        return Err(invalid());
    }
    let index = states.len();
    states.push(state);
    Ok(index)
}

fn emit(
    expression: &Expr,
    mut end: usize,
    states: &mut Vec<State>,
    budget: &mut usize,
) -> Result<usize, Error> {
    // Empty and nested repetitions must consume expansion budget too.
    *budget = budget.checked_sub(1).ok_or_else(invalid)?;
    match expression {
        Expr::Atom(atom) => push(states, State::Byte(atom.clone(), end)),
        Expr::Start => push(states, State::Start(end)),
        Expr::End => push(states, State::End(end)),
        Expr::Alternatives(parts) => {
            let mut branch = end;
            for (index, part) in parts.iter().enumerate() {
                let start = emit(part, end, states, budget)?;
                branch = if index == 0 {
                    start
                } else {
                    push(states, State::Branch(branch, start))?
                };
            }
            Ok(branch)
        }
        Expr::Sequence(parts) => {
            for part in parts.iter().rev() {
                end = emit(part, end, states, budget)?;
            }
            Ok(end)
        }
        Expr::Repeat(term, min, max) => {
            if let Some(max) = max {
                for _ in *min..*max {
                    let maybe = emit(term, end, states, budget)?;
                    end = push(states, State::Branch(maybe, end))?;
                }
            } else {
                let branch = push(states, State::Branch(end, end))?;
                let loop_start = emit(term, branch, states, budget)?;
                states[branch] = State::Branch(loop_start, end);
                end = branch;
            }
            for _ in 0..*min {
                end = emit(term, end, states, budget)?;
            }
            Ok(end)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_uses_leftmost_longest_nonoverlapping_matches() -> Result<(), Error> {
        let mut work = 10_000;
        for (pattern, input, count) in [
            (&b"a|aa"[..], &b"aaaaa"[..], 3),
            (b"^a{2,3}$", b"a\naa\naaa\naaaa\n", 2),
            (b"[^a]+", b"x\nx\n", 2),
            (b"a*", b"aab", 2),
            (b"$", b"x\nx", 2),
            (b"^$", b"x\n", 1),
        ] {
            assert_eq!(
                Regex::compile(pattern, false)?.count(input, false, &mut work)?,
                count
            );
        }
        Ok(())
    }

    #[test]
    fn compilation_and_matching_have_independent_work_bounds() -> Result<(), Error> {
        assert!(Regex::compile(b"((){4096}){4096}", false).is_err());
        let pattern = Regex::compile(b"^(a|aa)*b$", false)?;
        assert!(pattern.count(&[b'a'; 1024], false, &mut 500).is_err());
        assert_eq!(pattern.count(&[b'a'; 1024], false, &mut 32_000)?, 0);
        Ok(())
    }
}
