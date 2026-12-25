//! Select matching lines from a whole buffer.
//!
//! Every pattern is searched from the end of its last matching line, so
//! lines without a match are never split, copied or visited one by one.

use std::ops::Range;

use bstr::ByteSlice;

use super::{Error, Pattern, Query, charge, dfa::Dfa, extended::Regex, word_end, word_start};

/// Bytes to fold at a time, small enough to stay in a processor cache.
const FOLD_WINDOW: usize = if cfg!(test) { 32 } else { 64 * 1024 };

/// A compiled search shared by all workers.
pub(super) enum Search {
    Literal(Vec<u8>, Box<bstr::Finder<'static>>),
    Regex(Regex),
    /// An empty pattern matches every line, but never a whole word.
    Empty,
    /// Lines cannot contain a newline.
    Never,
}

impl Search {
    pub(super) fn compile(raw: &[u8], query: &Query<'_>) -> Result<Self, Error> {
        let regex = if query.extended && !query.fixed {
            Regex::compile(raw, query.ignore_case)?
        } else {
            match Pattern::compile(raw, query.fixed, query.ignore_case)? {
                Pattern::Fixed { needle, .. } => return Ok(Self::literal(needle)),
                Pattern::Extended(regex) => regex,
                Pattern::Basic { start, end, atoms } => Regex::from_basic(start, end, atoms)?,
            }
        };
        Ok(match regex.exact {
            Some(needle) => Self::literal(needle),
            None => Self::Regex(regex),
        })
    }

    fn literal(needle: Vec<u8>) -> Self {
        if needle.is_empty() {
            Self::Empty
        } else if needle.contains(&b'\n') {
            Self::Never
        } else {
            let finder = Box::new(bstr::Finder::new(&needle).into_owned());
            Self::Literal(needle, finder)
        }
    }
}

/// One pattern's tables and its position in the current buffer.
struct Cursor<'a> {
    search: &'a Search,
    /// The next matching line, or `None` after the last.
    next: Option<Range<usize>>,
    /// A literal occurred somewhere in the buffer, if only within a word.
    occurs: bool,
    /// The next occurrence of each required literal of a regex.
    hits: Vec<Option<usize>>,
    dfa: Option<Dfa>,
    /// Finds how far a match extends from a word boundary.
    longest: Option<Dfa>,
}

pub(super) struct Matcher<'a> {
    query: &'a Query<'a>,
    cursors: Vec<Cursor<'a>>,
    folded: Vec<u8>,
    states: Vec<bool>,
}

/// Where the search stands within one buffer.
pub(super) struct Lines<'m, 'a, 'd> {
    matcher: &'m mut Matcher<'a>,
    data: &'d [u8],
    /// The whole lines being searched, to which cursors are relative.
    window: Range<usize>,
    /// The next line to consider.
    at: usize,
}

impl<'a> Matcher<'a> {
    pub(super) fn new(query: &'a Query<'a>, searches: &'a [Search]) -> Self {
        let cursors = searches.iter().map(|search| {
            let regex = match search {
                Search::Regex(regex) => Some(regex),
                _ => None,
            };
            Cursor {
                search,
                next: None,
                occurs: false,
                hits: Vec::new(),
                dfa: regex.map(|regex| Dfa::new(regex, false)),
                longest: regex
                    .filter(|_| query.word)
                    .map(|regex| Dfa::new(regex, true)),
            }
        });
        Self {
            query,
            cursors: cursors.collect(),
            folded: Vec::new(),
            states: Vec::new(),
        }
    }

    /// Begin a buffer.
    pub(super) fn lines<'m, 'd>(
        &'m mut self,
        data: &'d [u8],
        budget: &mut usize,
    ) -> Result<Lines<'m, 'a, 'd>, Error> {
        let mut lines = Lines {
            matcher: self,
            data,
            window: 0..0,
            at: 0,
        };
        for cursor in &mut lines.matcher.cursors {
            cursor.occurs = false;
        }
        lines.slide(budget)?;
        Ok(lines)
    }

    /// Release a buffer grown for an unusually large file.
    pub(super) fn trim(&mut self, limit: usize) {
        if self.folded.capacity() > limit {
            self.folded = Vec::new();
        }
    }
}

impl Lines<'_, '_, '_> {
    /// Whether the selected lines come straight from literal searches.
    pub(super) fn literal(&self) -> bool {
        let mut cursors = self.matcher.cursors.iter();
        !self.matcher.query.invert && cursors.all(|c| matches!(c.search, Search::Literal(..)))
    }

    /// Whether literal searches alone rejected what has been searched.
    pub(super) fn literals_absent(&self) -> bool {
        self.literal() && self.matcher.cursors.iter().all(|c| !c.occurs)
    }

    /// Search the next window. Only case folding needs more than one, so that
    /// its copy stays small. Folding is ASCII, so offsets are unchanged.
    fn slide(&mut self, budget: &mut usize) -> Result<(), Error> {
        let start = self.window.end;
        let mut end = self.data.len();
        if self.matcher.query.ignore_case && end - start > FOLD_WINDOW {
            let least = start + FOLD_WINDOW;
            if let Some(at) = self.data[least..].find_byte(b'\n') {
                end = least + at + 1;
            }
        }
        self.window = start..end;
        self.at = start;
        let window = &self.data[self.window.clone()];
        if self.matcher.query.ignore_case {
            let folded = &mut self.matcher.folded;
            folded.clear();
            folded.extend_from_slice(window);
            folded.make_ascii_lowercase();
        }
        self.advance(None, budget)
    }

    /// Move the cursors at the line which starts at `line`, or all of them,
    /// to their next line from `self.at`.
    fn advance(&mut self, line: Option<usize>, budget: &mut usize) -> Result<(), Error> {
        let Matcher {
            query,
            cursors,
            folded,
            states,
        } = &mut *self.matcher;
        let text = if query.ignore_case {
            folded.as_slice()
        } else {
            &self.data[self.window.clone()]
        };
        for cursor in cursors {
            if line.is_none() {
                cursor.begin();
            } else if cursor.next.as_ref().map(|l| l.start) != line {
                continue;
            }
            cursor.advance(
                text,
                self.at - self.window.start,
                query.word,
                states,
                budget,
            )?;
        }
        Ok(())
    }

    /// The next selected line, without its newline.
    pub(super) fn next(&mut self, budget: &mut usize) -> Result<Option<Range<usize>>, Error> {
        loop {
            let base = self.window.start;
            let found = self.matcher.cursors.iter().filter_map(|c| c.next.clone());
            let found = found.min_by_key(|line| line.start);
            let invert = self.matcher.query.invert;
            if invert
                && self.at < self.window.end
                && found.as_ref().is_none_or(|l| base + l.start != self.at)
            {
                let rest = &self.data[self.at..];
                let line = self.at..self.at + rest.find_byte(b'\n').unwrap_or(rest.len());
                self.at = line.end + 1;
                return Ok(Some(line));
            }
            if let Some(line) = found {
                self.at = base + line.end + 1;
                self.advance(Some(line.start), budget)?;
                if !invert {
                    return Ok(Some(base + line.start..base + line.end));
                }
            } else if self.window.end < self.data.len() {
                self.slide(budget)?;
            } else {
                return Ok(None);
            }
        }
    }
}

fn line_at(text: &[u8], from: usize, at: usize) -> Range<usize> {
    let start = text[from..at]
        .rfind_byte(b'\n')
        .map_or(from, |i| from + i + 1);
    let end = text[at..].find_byte(b'\n').map_or(text.len(), |i| at + i);
    start..end
}

impl Cursor<'_> {
    fn begin(&mut self) {
        self.next = None;
        self.hits.clear();
        if let Search::Regex(regex) = self.search {
            // No literal of this buffer has been looked up yet.
            self.hits.resize(regex.literals.len(), None);
        }
    }

    /// Find the next matching line which starts at or after `from`.
    fn advance(
        &mut self,
        text: &[u8],
        from: usize,
        word: bool,
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<(), Error> {
        let mut from = from;
        self.next = None;
        while from < text.len() {
            let line = match self.search {
                Search::Never => return Ok(()),
                Search::Empty if word => return Ok(()),
                Search::Empty => line_at(text, from, from),
                Search::Literal(needle, finder) => {
                    let Some(at) = finder.find(&text[from..]) else {
                        return Ok(());
                    };
                    self.occurs = true;
                    let line = line_at(text, from, from + at);
                    if word && !literal_word(&text[line.clone()], needle, finder, budget)? {
                        from = line.end + 1;
                        continue;
                    }
                    line
                }
                Search::Regex(regex) => {
                    let Some(line) = self.candidate(regex, text, from, states, budget)? else {
                        return Ok(());
                    };
                    if word && !self.regex_word(regex, &text[line.clone()], budget)? {
                        from = line.end + 1;
                        continue;
                    }
                    line
                }
            };
            self.next = Some(line);
            return Ok(());
        }
        Ok(())
    }

    /// The next line which matches `regex`, ignoring word boundaries.
    fn candidate(
        &mut self,
        regex: &Regex,
        text: &[u8],
        mut from: usize,
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<Option<Range<usize>>, Error> {
        if regex.literals.is_empty()
            && let Some(dfa) = &mut self.dfa
        {
            match dfa.find(regex, text, from, budget)? {
                Ok(at) => return Ok(at.map(|at| line_at(text, from, at))),
                Err(_) => self.dfa = None,
            }
        }
        while from < text.len() {
            let line = if regex.literals.is_empty() {
                line_at(text, from, from)
            } else {
                for (hit, finder) in self.hits.iter_mut().zip(&regex.literals) {
                    if hit.is_none_or(|at| at < from) {
                        *hit = Some(finder.find(&text[from..]).map_or(text.len(), |i| from + i));
                    }
                }
                match self.hits.iter().flatten().min() {
                    Some(&at) if at < text.len() => line_at(text, from, at),
                    _ => return Ok(None),
                }
            };
            if regex.complete && !regex.literals.is_empty() {
                return Ok(Some(line));
            }
            let bytes = &text[line.clone()];
            let matched = match &mut self.dfa {
                // The DFA reports an unterminated empty line as no line.
                Some(dfa) if !bytes.is_empty() => match dfa.find(regex, bytes, 0, budget)? {
                    Ok(at) => at.is_some(),
                    Err(_) => {
                        self.dfa = None;
                        continue;
                    }
                },
                _ => regex.matches(bytes, states, budget, false)?,
            };
            if matched {
                return Ok(Some(line));
            }
            from = line.end + 1;
        }
        Ok(None)
    }

    /// Git accepts a word only if the longest match from some offset is
    /// delimited on both sides. Fall back to one backward pass if trying
    /// each word start would reread a long line many times.
    fn regex_word(
        &mut self,
        regex: &Regex,
        line: &[u8],
        budget: &mut usize,
    ) -> Result<bool, Error> {
        if let Some(dfa) = &mut self.longest {
            let initial = *budget;
            let limit = 16 * line.len() + 64;
            for start in (0..line.len()).filter(|&start| word_start(line, start)) {
                let end = match dfa.longest(regex, line, start, budget)? {
                    Ok(end) => end.unwrap_or(start),
                    Err(_) => {
                        self.longest = None;
                        return regex.longest_word_match(line, budget);
                    }
                };
                if end > start && word_end(line, end) {
                    return Ok(true);
                }
                if initial - *budget > limit {
                    return regex.longest_word_match(line, budget);
                }
            }
            return Ok(false);
        }
        regex.longest_word_match(line, budget)
    }
}

fn literal_word(
    line: &[u8],
    needle: &[u8],
    finder: &bstr::Finder<'_>,
    budget: &mut usize,
) -> Result<bool, Error> {
    let mut offset = 0;
    while let Some(found) = finder.find(&line[offset..]) {
        let start = offset + found;
        if word_start(line, start) && word_end(line, start + needle.len()) {
            return Ok(true);
        }
        // Overlapping occurrences reread the needle.
        charge(budget, needle.len())?;
        offset = start + 1;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::Binary;

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ (value >> 31)) % limit as u64) as usize
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }
    }

    fn query(ignore_case: bool, word: bool, invert: bool) -> Query<'static> {
        Query {
            binary: Binary::Text,
            threads: 1,
            recurse_submodules: false,
            patterns: &[],
            fixed: false,
            extended: true,
            ignore_case,
            invert,
            word,
            without_match: false,
            summary: false,
            before: 0,
            after: 0,
            paths: &[],
            revisions: &[],
        }
    }

    fn expression(random: &mut SplitMix64, depth: usize) -> String {
        const ATOMS: &[&str] = &[
            "a",
            "b",
            "C",
            "_",
            " ",
            ".",
            "ab",
            "abc",
            "[ab]",
            "[^a]",
            "[[:upper:]]",
            "\\.",
        ];
        match random.below(if depth > 2 { 4 } else { 9 }) {
            0..=3 => random.pick(ATOMS).into(),
            4 | 5 => (0..=random.below(3))
                .map(|_| expression(random, depth + 1))
                .collect(),
            6 => format!(
                "({}|{})",
                expression(random, depth + 1),
                expression(random, depth + 1)
            ),
            _ => {
                let count = random.pick(&["*", "+", "?", "{2}", "{1,3}", "{2,}"]);
                format!("({}){count}", expression(random, depth + 1))
            }
        }
    }

    fn selected(
        patterns: &[String],
        query: &Query<'_>,
        text: &[u8],
    ) -> Result<Vec<Range<usize>>, Error> {
        let compile = |raw: &String| Search::compile(raw.as_bytes(), query);
        let searches = patterns
            .iter()
            .map(compile)
            .collect::<Result<Vec<_>, _>>()?;
        let mut matcher = Matcher::new(query, &searches);
        let mut budget = 1 << 30;
        let mut lines = matcher.lines(text, &mut budget)?;
        std::iter::from_fn(|| lines.next(&mut budget).transpose()).collect()
    }

    /// Match each line by itself, with no literal, table or window.
    fn model(
        patterns: &[String],
        query: &Query<'_>,
        text: &[u8],
    ) -> Result<Vec<Range<usize>>, Error> {
        let compile = |raw: &String| Regex::compile(raw.as_bytes(), query.ignore_case);
        let regexes = patterns
            .iter()
            .map(compile)
            .collect::<Result<Vec<_>, _>>()?;
        let mut lines = Vec::new();
        let mut at = 0;
        for line in text.split_inclusive(|&b| b == b'\n') {
            let range = at..at + line.strip_suffix(b"\n").unwrap_or(line).len();
            at += line.len();
            let mut bytes = text[range.clone()].to_vec();
            if query.ignore_case {
                bytes.make_ascii_lowercase();
            }
            let mut found = false;
            for regex in &regexes {
                found |= regex.matches(&bytes, &mut Vec::new(), &mut (1 << 30), query.word)?;
            }
            if found != query.invert {
                lines.push(range);
            }
        }
        Ok(lines)
    }

    fn agree(patterns: &[String], query: &Query<'_>, text: &[u8]) -> Result<(), Error> {
        assert_eq!(
            selected(patterns, query, text)?,
            model(patterns, query, text)?,
            "{patterns:?} -i {} -w {} -v {} {:?}",
            query.ignore_case,
            query.word,
            query.invert,
            text.as_bstr()
        );
        Ok(())
    }

    #[test]
    fn whole_buffer_search_agrees_with_one_line_at_a_time() -> Result<(), Error> {
        let runs = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(400);
        for seed in 0..runs {
            let mut random = SplitMix64(seed);
            let mut text = String::new();
            for _ in 0..random.below(12) {
                for _ in 0..random.pick(&["", "1", "1234", "123456789012345678"]).len() {
                    text += random.pick(&["a", "b", "c", "A", "B", "C", "_", " ", ".", "\0"]);
                }
                text += "\n";
            }
            if random.below(4) == 0 {
                text.pop();
            }
            let patterns = (0..=random.below(3))
                .map(|_| {
                    let start = random.pick(&["", "", "", "^"]);
                    let end = random.pick(&["", "", "", "$"]);
                    format!("{start}{}{end}", expression(&mut random, 0))
                })
                .collect::<Vec<_>>();
            for flags in 0..8 {
                let query = query(flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                agree(&patterns, &query, text.as_bytes())?;
            }
        }
        Ok(())
    }

    #[test]
    fn pinned_searches_agree_with_one_line_at_a_time() -> Result<(), Error> {
        // Rows with the same waiting states differ if only one accepts.
        let text = b"xfooobar\nuse some Error\nan Error\n\nfobar error\nfo";
        for pattern in [
            "fo+bar",
            "^use.*Error",
            "[a-z]*Error",
            "[a-z]*or",
            "^$",
            "o$",
        ] {
            for flags in 0..8 {
                let query = query(flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                agree(&[pattern.into()], &query, text)?;
            }
        }
        // This needs more rows than the table holds, so the NFA takes over.
        let mut random = SplitMix64(7);
        let text = (0..60_000).map(|i| match random.below(2) {
            _ if i % 97 == 96 => b'\n',
            0 => b'a',
            _ => b'b',
        });
        let text = text.collect::<Vec<_>>();
        agree(
            &["a[ab]{14}b[ab]{3}a$".into()],
            &query(false, false, false),
            &text,
        )
    }

    #[test]
    fn search_work_is_linear_in_the_text() -> Result<(), Error> {
        for (pattern, word) in [
            ("^(a|aa)*b$", false),
            ("a.*a.*a.*b", false),
            ("[a-z]+", true),
            ("aaa", true),
            ("(a|aa)+", true),
        ] {
            // Both one long line and many short ones.
            for unit in ["aaaaaaaa", "aaa_aaa\n", "aa aa aa"] {
                let work = |n: usize| -> Result<usize, Error> {
                    let query = query(true, word, false);
                    let search = [Search::compile(pattern.as_bytes(), &query)?];
                    let mut matcher = Matcher::new(&query, &search);
                    let mut budget = 1 << 40;
                    let text = unit.repeat(n);
                    let mut lines = matcher.lines(text.as_bytes(), &mut budget)?;
                    while lines.next(&mut budget)?.is_some() {}
                    Ok((1usize << 40) - budget)
                };
                let (small, double, large) = (work(500)?, work(1000)?, work(2000)?);
                assert!(
                    double <= 2 * small + 4096 && large <= 4 * small + 4096,
                    "{pattern} {unit:?}: {small} {double} {large}"
                );
            }
        }
        Ok(())
    }
}
