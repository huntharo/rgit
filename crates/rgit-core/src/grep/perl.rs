//! A bounded, ordered backtracking machine for grep -P. Unlike the POSIX
//! matcher, alternatives and greedy/lazy branches have a specified priority.
//! Repetition never recurses on the Rust stack. Assertions share the caller's
//! work and stack limits, and only successful positive assertions keep captures.
use super::{Error, charge, word_end, word_start};
use std::ops::Range;

mod parse;

const MAX_CODE: usize = 8192;
const MAX_STACK: usize = 131072;
const UNSET: usize = usize::MAX;
// Two offsets for each capture, followed by one progress slot per nested loop.
type Registers = [usize; 48];

fn invalid() -> Error {
    Error::UnsupportedCapability("invalid or unsupported Perl regular expression")
}
fn exhausted() -> Error {
    Error::UnsupportedCapability("Perl regular expression work limit")
}

enum Expr {
    Sequence(Vec<Expr>),
    Alternatives(Vec<Expr>),
    Repeat(Box<Expr>, usize, Option<usize>, bool),
    Group(Box<Expr>, usize),
    Look(Box<Expr>, bool, Option<usize>),
    Reference(usize, bool),
    Consume(Class),
    Start(bool),
    End,
    Boundary(bool),
}

impl Expr {
    /// A case-sensitive ASCII run in the outer concatenation must occur
    /// on every matching line. Leave alternation, repetitions, assertions,
    /// groups and case folding to the VM.
    fn required_literal(&self) -> Option<Box<bstr::Finder<'static>>> {
        let Self::Alternatives(branches) = self else {
            return None;
        };
        let [Self::Sequence(terms)] = branches.as_slice() else {
            return None;
        };
        let mut run = Vec::new();
        let mut best = Vec::new();
        for term in terms {
            if let Self::Consume(class) = term
                && !class.negated
                && !class.fold
                && let [Item::Char(c)] = class.items.as_slice()
                && c.is_ascii()
                && *c != '\n'
            {
                run.push(*c as u8);
            } else {
                if run.len() > best.len() {
                    std::mem::swap(&mut best, &mut run);
                }
                run.clear();
            }
        }
        let needle = if run.len() > best.len() { run } else { best };
        (needle.len() >= 2).then(|| Box::new(bstr::Finder::new(&needle).into_owned()))
    }

    fn width(&self) -> Option<usize> {
        match self {
            Self::Sequence(parts) => parts
                .iter()
                .try_fold(0usize, |n, p| n.checked_add(p.width()?)),
            Self::Alternatives(parts) => {
                // Each parsed group has an Alternatives node, even when
                // it contains one branch. Visit each child exactly once.
                let (first, rest) = parts.split_first()?;
                let width = first.width()?;
                rest.iter()
                    .all(|p| p.width() == Some(width))
                    .then_some(width)
            }
            Self::Repeat(e, n, Some(m), _) if n == m => e.width()?.checked_mul(*n),
            Self::Group(e, _) => e.width(),
            Self::Look(..) | Self::Boundary(_) | Self::Start(_) | Self::End => Some(0),
            Self::Consume(_) => Some(1),
            Self::Reference(..) | Self::Repeat(..) => None,
        }
    }

    fn nullable(&self) -> bool {
        match self {
            Self::Sequence(parts) => parts.iter().all(Self::nullable),
            Self::Alternatives(parts) => parts.iter().any(Self::nullable),
            Self::Repeat(e, n, _, _) => *n == 0 || e.nullable(),
            Self::Group(e, _) => e.nullable(),
            Self::Consume(_) => false,
            _ => true,
        }
    }
}

#[derive(Clone)]
enum Item {
    Char(char),
    Range(char, char),
    Category(u8),
}

#[derive(Clone)]
struct Class {
    items: Vec<Item>,
    negated: bool,
    fold: bool,
}

fn read(bytes: &[u8], unicode: bool) -> Option<(char, usize)> {
    let b = *bytes.first()?;
    if !unicode || b.is_ascii() {
        return Some((char::from(b), 1));
    }
    let n = match b {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    Some((
        std::str::from_utf8(bytes.get(..n)?).ok()?.chars().next()?,
        n,
    ))
}

fn previous(bytes: &[u8], at: usize, unicode: bool) -> Option<usize> {
    let mut i = at.checked_sub(1)?;
    if unicode {
        while i > 0 && at - i < 4 && bytes[i] & 0xc0 == 0x80 {
            i -= 1;
        }
        if read(&bytes[i..at], true)?.1 != at - i {
            return None;
        }
    }
    Some(i)
}

fn equal(a: char, b: char, fold: bool, unicode: bool) -> bool {
    a == b
        || fold
            && (a.eq_ignore_ascii_case(&b)
                || unicode
                    && (a.to_lowercase().eq(b.to_lowercase())
                        || a.to_uppercase().eq(b.to_uppercase())))
}

// Unicode decimal digits occur in contiguous blocks of ten. Numeric also
// includes fractions and superscripts, which do not belong to \d.
fn decimal(c: char) -> bool {
    const ZEROS: &[u32] = &[
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
        0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x10d40, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450,
        0x114d0, 0x11650, 0x116c0, 0x116d0, 0x116da, 0x11730, 0x118e0, 0x11950, 0x11bf0, 0x11c50,
        0x11d50, 0x11da0, 0x11f50, 0x16130, 0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce,
        0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
    ];
    let n = c as u32;
    let idx = ZEROS.partition_point(|&z| z <= n);
    idx != 0 && n - ZEROS[idx - 1] < 10
}

fn word(c: char, unicode: bool) -> bool {
    c == '_'
        || if unicode {
            c.is_alphanumeric()
                || unicode_normalization::char::is_combining_mark(c)
                || matches!(
                    c,
                    '\u{203f}' | '\u{2040}' | '\u{2054}' | '\u{fe33}' | '\u{fe34}' | '\u{fe4d}'
                        ..='\u{fe4f}' | '\u{ff3f}'
                )
        } else {
            c.is_ascii_alphanumeric()
        }
}

// A range consumes one scalar. Whole-string case expansions (e.g. ß → SS)
// cannot contribute individual letters to a range.
fn single(mut mapping: impl Iterator<Item = char>) -> Option<char> {
    let first = mapping.next()?;
    mapping.next().is_none().then_some(first)
}

impl Class {
    fn accepts(&self, c: char, unicode: bool) -> bool {
        self.items.iter().any(|item| match *item {
            Item::Char(v) => equal(c, v, self.fold, unicode),
            Item::Range(a, b) => {
                let contains = |v| (a..=b).contains(&v);
                contains(c)
                    || self.fold
                        && (contains(c.to_ascii_lowercase())
                            || contains(c.to_ascii_uppercase())
                            || unicode
                                && (single(c.to_lowercase()).is_some_and(contains)
                                    || c != 'ı' && single(c.to_uppercase()).is_some_and(contains)
                                    || c == 'K' && contains('K')
                                    || c == 'ſ' && contains('s')))
            }
            Item::Category(k) => {
                let hit = match k.to_ascii_lowercase() {
                    b'd' => {
                        if unicode {
                            decimal(c)
                        } else {
                            c.is_ascii_digit()
                        }
                    }
                    b'w' => word(c, unicode),
                    _ => {
                        if unicode {
                            c.is_whitespace()
                        } else {
                            matches!(c, '\t'..='\r' | ' ')
                        }
                    }
                };
                hit != k.is_ascii_uppercase()
            }
        }) != self.negated
    }
}

enum Inst {
    Accept,
    Consume(Class, usize),
    Reference(usize, bool, usize),
    Split(usize, usize),
    Save(usize, usize),
    Close(usize, usize, usize),
    Progress(usize, usize, usize),
    Look {
        start: usize,
        positive: bool,
        behind: Option<usize>,
        next: usize,
    },
    Start(bool, usize),
    End(usize),
    Boundary(bool, usize),
}

pub(super) struct Regex {
    code: Vec<Inst>,
    start: usize,
    unicode: bool,
    pub(super) required: Option<Box<bstr::Finder<'static>>>,
    pub(super) restart_window: usize,
}

impl Regex {
    pub fn compile(raw: &[u8], fold: bool, unicode: bool) -> Result<Self, Error> {
        let expr = parse::parse(raw, fold, unicode)?;
        let mut compiler = Compiler {
            code: vec![Inst::Accept],
            left: MAX_CODE,
        };
        let start = compiler.emit(&expr, 0, 20)?;
        // Removing a prefix can only change matches whose start is close
        // enough to observe the cut. Bound nested lookbehinds by the sum of
        // their widths, plus one character for a boundary or start test.
        let mut behind = 0usize;
        let mut boundary = false;
        for op in &compiler.code {
            match op {
                Inst::Boundary(..) | Inst::Start(..) => boundary = true,
                Inst::Look {
                    behind: Some(n), ..
                } => behind = behind.saturating_add(*n),
                _ => {}
            }
        }
        Ok(Self {
            required: expr.required_literal(),
            restart_window: behind
                .saturating_add(usize::from(boundary))
                .saturating_mul(if unicode { 4 } else { 1 }),
            code: compiler.code,
            start,
            unicode,
        })
    }

    pub fn find(
        &self,
        bytes: &[u8],
        bol: bool,
        whole: bool,
        budget: &mut usize,
    ) -> Result<Option<Range<usize>>, Error> {
        self.find_before(bytes, bol, whole, budget, bytes.len().saturating_add(1))
    }

    /// Limit candidate starts only. The matcher must still see the entire
    /// remaining subject for greedy matches, end anchors and lookahead.
    pub(super) fn find_before(
        &self,
        bytes: &[u8],
        bol: bool,
        whole: bool,
        budget: &mut usize,
        stop: usize,
    ) -> Result<Option<Range<usize>>, Error> {
        let mut vm = Machine {
            regex: self,
            bytes,
            bol,
            stack: Vec::new(),
            fuel: (1_000_000usize.saturating_add(bytes.len().saturating_mul(64))).min(*budget),
        };
        let initial = vm.fuel;
        let mut at = 0;
        let mut result = None;
        while at <= bytes.len() && at < stop {
            // Charge skipped candidates too, including whole-word scans.
            vm.spend(1)?;
            if (!whole || word_start(bytes, at))
                && let Some(end) = vm.run(self.start, at, &mut [UNSET; 48])?
                && (!whole || at < end && word_end(bytes, end))
            {
                result = Some(at..end);
                break;
            }
            at += read(&bytes[at..], self.unicode).map_or(1, |(_, len)| len);
        }
        charge(budget, initial - vm.fuel)?;
        Ok(result)
    }
}

struct Compiler {
    code: Vec<Inst>,
    left: usize,
}

impl Compiler {
    fn add(&mut self, inst: Inst) -> usize {
        let pc = self.code.len();
        self.code.push(inst);
        pc
    }
    fn emit(&mut self, e: &Expr, next: usize, reg: usize) -> Result<usize, Error> {
        // Charge even empty subexpressions and class storage, so nested
        // counted repeats cannot expand exponentially at compile time.
        self.left = self.left.checked_sub(1).ok_or_else(invalid)?;
        let start = match e {
            Expr::Sequence(terms) => terms
                .iter()
                .rev()
                .try_fold(next, |n, t| self.emit(t, n, reg))?,
            Expr::Alternatives(parts) => {
                let (last, rest) = parts.split_last().ok_or_else(invalid)?;
                let mut start = self.emit(last, next, reg)?;
                for expr in rest.iter().rev() {
                    let first = self.emit(expr, next, reg)?;
                    start = self.add(Inst::Split(first, start));
                }
                start
            }
            Expr::Group(sub, slot) => {
                // Backreferences see the last completed capture until close.
                if reg >= 48 {
                    return Err(invalid());
                }
                let end = self.add(Inst::Close(slot * 2, reg, next));
                let body = self.emit(sub, end, reg + 1)?;
                self.add(Inst::Save(reg, body))
            }
            Expr::Repeat(sub, min, max, lazy) => {
                let split = |body, exit| {
                    if *lazy {
                        Inst::Split(exit, body)
                    } else {
                        Inst::Split(body, exit)
                    }
                };
                let mut pc = next;
                if let Some(max) = max {
                    for _ in *min..*max {
                        let body = self.emit(sub, pc, reg)?;
                        pc = self.add(split(body, next));
                    }
                } else {
                    let choice = self.add(Inst::Accept);
                    let body = if sub.nullable() {
                        if reg >= 48 {
                            return Err(invalid());
                        }
                        let check = self.add(Inst::Progress(reg, choice, next));
                        let body = self.emit(sub, check, reg + 1)?;
                        self.add(Inst::Save(reg, body))
                    } else {
                        self.emit(sub, choice, reg)?
                    };
                    self.code[choice] = split(body, next);
                    pc = choice;
                }
                for _ in 0..*min {
                    pc = self.emit(sub, pc, reg)?;
                }
                pc
            }
            Expr::Look(sub, positive, behind) => {
                let start = self.emit(sub, 0, reg)?;
                self.add(Inst::Look {
                    start,
                    positive: *positive,
                    behind: *behind,
                    next,
                })
            }
            Expr::Consume(class) => {
                self.left = self
                    .left
                    .checked_sub(class.items.len())
                    .ok_or_else(invalid)?;
                self.add(Inst::Consume(class.clone(), next))
            }
            Expr::Reference(n, fold) => self.add(Inst::Reference(*n, *fold, next)),
            Expr::Start(absolute) => self.add(Inst::Start(*absolute, next)),
            Expr::End => self.add(Inst::End(next)),
            Expr::Boundary(positive) => self.add(Inst::Boundary(*positive, next)),
        };
        Ok(start)
    }
}

enum Frame {
    Resume(usize, usize),
    Undo(usize, usize),
}

struct Machine<'a> {
    regex: &'a Regex,
    bytes: &'a [u8],
    bol: bool,
    stack: Vec<Frame>,
    fuel: usize,
}

impl Machine<'_> {
    fn spend(&mut self, n: usize) -> Result<(), Error> {
        self.fuel = self.fuel.checked_sub(n).ok_or_else(exhausted)?;
        Ok(())
    }
    fn push(&mut self, frame: Frame) -> Result<(), Error> {
        if self.stack.len() >= MAX_STACK {
            return Err(exhausted());
        }
        self.stack.push(frame);
        Ok(())
    }

    fn reference(
        &mut self,
        reg: &Registers,
        slot: usize,
        fold: bool,
        mut at: usize,
    ) -> Result<Option<usize>, Error> {
        let (mut i, end) = (reg[2 * slot], reg[2 * slot + 1]);
        if end == UNSET || i > end {
            return Ok(None);
        }
        self.spend(end - i)?;
        while i < end {
            let Some((a, x)) = read(&self.bytes[i..end], self.regex.unicode) else {
                return Ok(None);
            };
            let Some((b, y)) = read(&self.bytes[at..], self.regex.unicode) else {
                return Ok(None);
            };
            if !equal(a, b, fold, self.regex.unicode) {
                return Ok(None);
            }
            i += x;
            at += y;
        }
        Ok(Some(at))
    }

    fn run(
        &mut self,
        mut pc: usize,
        mut at: usize,
        reg: &mut Registers,
    ) -> Result<Option<usize>, Error> {
        let base = self.stack.len();
        let bytes = self.bytes;
        let unicode = self.regex.unicode;
        'execute: loop {
            self.spend(1)?;
            let next = match &self.regex.code[pc] {
                Inst::Accept => {
                    self.stack.truncate(base);
                    return Ok(Some(at));
                }
                Inst::Split(a, b) => {
                    self.push(Frame::Resume(*b, at))?;
                    Some(*a)
                }
                Inst::Save(slot, next) => {
                    if self.stack.len() > base {
                        self.push(Frame::Undo(*slot, reg[*slot]))?;
                    }
                    reg[*slot] = at;
                    Some(*next)
                }
                Inst::Close(slot, pending, next) => {
                    if self.stack.len() > base {
                        self.push(Frame::Undo(*slot, reg[*slot]))?;
                        self.push(Frame::Undo(slot + 1, reg[slot + 1]))?;
                    }
                    reg[*slot] = reg[*pending];
                    reg[slot + 1] = at;
                    Some(*next)
                }
                Inst::Progress(slot, repeat, exit) => {
                    Some(if reg[*slot] == at { *exit } else { *repeat })
                }
                Inst::Consume(class, next) => {
                    self.spend(class.items.len())?;
                    read(&bytes[at..], unicode).and_then(|(c, n)| {
                        if !class.accepts(c, unicode) {
                            return None;
                        }
                        at += n;
                        Some(*next)
                    })
                }
                Inst::Start(absolute, next) => {
                    (at == 0 && (*absolute || self.bol)).then_some(*next)
                }
                Inst::End(next) => (at == bytes.len()).then_some(*next),
                Inst::Boundary(positive, next) => {
                    let is_word =
                        |i| read(&bytes[i..], unicode).is_some_and(|(c, _)| word(c, unicode));
                    let left = previous(bytes, at, unicode).is_some_and(is_word);
                    ((left != is_word(at)) == *positive).then_some(*next)
                }
                Inst::Reference(slot, fold, next) => {
                    self.reference(reg, *slot, *fold, at)?.map(|end| {
                        at = end;
                        *next
                    })
                }
                Inst::Look {
                    start,
                    positive,
                    behind,
                    next,
                } => {
                    let mut from = Some(at);
                    for _ in 0..behind.unwrap_or(0) {
                        self.spend(1)?;
                        from = from.and_then(|pos| previous(bytes, pos, unicode));
                        if from.is_none() {
                            break;
                        }
                    }
                    let mut local = *reg;
                    let hit = if let Some(pos) = from {
                        self.run(*start, pos, &mut local)?
                            .is_some_and(|end| behind.is_none() || end == at)
                    } else {
                        false
                    };
                    if hit && *positive {
                        for (i, value) in local[..20].iter().enumerate() {
                            if reg[i] != *value {
                                if self.stack.len() > base {
                                    self.push(Frame::Undo(i, reg[i]))?;
                                }
                                reg[i] = *value;
                            }
                        }
                    }
                    (hit == *positive).then_some(*next)
                }
            };
            if let Some(next) = next {
                pc = next;
                continue;
            }
            while self.stack.len() > base {
                match self.stack.pop() {
                    Some(Frame::Resume(ip, pos)) => {
                        pc = ip;
                        at = pos;
                        continue 'execute;
                    }
                    Some(Frame::Undo(slot, value)) => reg[slot] = value,
                    None => break,
                }
            }
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backtracking_cannot_escape_compile_stack_and_execution_limits() -> Result<(), Error> {
        for pattern in ["(a+)+$", "(?:a|aa)*b", "(?=(a+)+$)", r"(a*)*\1b"] {
            let re = Regex::compile(pattern.as_bytes(), false, false)?;
            let mut fuel = 2048;
            assert!(
                matches!(
                    re.find(b"aaaaaaaaaaaaaaaaaaaaaaaa!", true, false, &mut fuel),
                    Err(Error::UnsupportedCapability(_))
                ),
                "{pattern}"
            );
        }
        for pattern in [
            "(?R)",
            "(?C)",
            "(?<=.*)x",
            "((?:){8192}){8192}",
            &"(".repeat(500),
        ] {
            assert!(Regex::compile(pattern.as_bytes(), false, false).is_err());
        }
        Ok(())
    }

    #[test]
    fn capture_rollback_and_nullable_repeat_make_progress() -> Result<(), Error> {
        for (pat, subject, span) in [
            (r"(a|ab)\1", "abab", 0..4),
            (r"(?:a?)*b", "aaab", 0..4),
            (r"(a)(b)(c)(d)(e)(f)(g)(h)(i)\9", "abcdefghii", 0..10),
            (r"(?=(ab))\1", "xxab", 2..4),
            (r"(?<=a{2})b", "aab", 2..3),
            (r"a.{1,3}?b", "aabb", 0..3),
            (r"(?i)a(?-i)b", "ABAb", 2..4),
        ] {
            let re = Regex::compile(pat.as_bytes(), false, true)?;
            assert_eq!(
                re.find(subject.as_bytes(), true, false, &mut 10000)?,
                Some(span),
                "{pat}"
            );
        }
        Ok(())
    }

    #[test]
    fn unicode_ranges_require_single_scalar_folds() -> Result<(), Error> {
        let re = Regex::compile(b"^[A-Z]$", true, true)?;
        for (c, hit) in [
            ('S', true),
            ('s', true),
            ('ſ', true),
            ('K', true),
            ('ß', false),
            ('ﬀ', false),
            ('İ', false),
        ] {
            assert_eq!(
                re.find(c.to_string().as_bytes(), true, false, &mut 1000)?
                    .is_some(),
                hit,
                "{c}"
            );
        }
        Ok(())
    }

    #[test]
    fn fixed_width_assertions_scale_with_subject_bytes() -> Result<(), Error> {
        let re = Regex::compile(b"(?<=EXPORT_SYMBOL_)GPL", false, false)?;
        let mut first = 0;
        for n in [256, 512, 1024] {
            let mut bytes = vec![b'x'; n];
            bytes.extend_from_slice(b"EXPORT_SYMBOL_GPL");
            let mut fuel = 100_000;
            assert_eq!(
                re.find(&bytes, true, false, &mut fuel)?,
                Some(n + 14..n + 17)
            );
            let work = 100_000 - fuel;
            if first == 0 {
                first = work;
            }
            assert!(work <= first * n / 256, "{n} {work}");
        }
        Ok(())
    }
}
