//! Function-aware grep context. Classify each line once. Retain only
//! the latest heading and the start of its nonblank preamble.
use super::{
    ContextLine, Error, Heading, Line, Options, Ordering, Query, Range, Row, Scan, charge,
};
use bstr::ByteSlice;

impl Options<'_> {
    pub(super) fn functions(&self, query: &Query<'_>) -> bool {
        !query.summary && (self.show_function || self.function_context)
    }
}

pub(super) fn expand(
    scan: &Scan<'_>,
    data: &[u8],
    selected: &[(usize, Range<usize>)],
    heading: Option<&Heading>,
    budget: &mut usize,
) -> Result<Vec<ContextLine>, Error> {
    let whole = scan.options.function_context;
    let mut hits = selected.iter().peekable();
    let mut states = Vec::new();
    let mut rows: Vec<ContextLine> = Vec::new();
    let mut header = None;
    let mut preamble = 0;
    let mut start = 0;
    let mut in_body = false;
    let mut after = 0;
    let mut offset = 0;
    for (number, raw) in data.split_inclusive(|&b| b == b'\n').enumerate() {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        let range = offset..offset + line.len();
        offset += raw.len();
        if let Some(stats) = scan.stats {
            stats.function_lines.fetch_add(1, Ordering::Relaxed);
        }
        let is_header = match heading {
            Some(driver) => driver.is_header(line, &mut states, budget)?,
            None => line
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || b"_$".contains(b)),
        };
        let blank = line.trim_ascii().is_empty();
        if is_header {
            in_body = false;
        }
        if hits.next_if(|(n, _)| *n == number).is_some() {
            let mut first = number.saturating_sub(scan.query.before);
            if whole {
                first = first.min(if is_header { preamble } else { start });
            }
            // With -o, Git tests separators even for context with no
            // printable spans. Mark the overlap with the previous tail
            // once, stopping at the previous hit to keep work linear.
            if whole && scan.options.only_matching && !scan.query.invert {
                if in_body && !blank {
                    // The hit confirms pending blanks belong to the tail.
                    leading(&mut rows, data, number, range.start, 0, None, budget)?;
                }
                for (n, kind, _) in rows.iter_mut().rev() {
                    if *n < first || *kind != Row::Context {
                        break;
                    }
                    *kind = Row::Revisited;
                }
            }
            // -p searches strictly before the hit. -W treats a matching
            // header as the beginning of its own function.
            let show = scan.options.show_function || !is_header;
            let function = header.as_ref().filter(|_| show);
            leading(
                &mut rows,
                data,
                number,
                range.start,
                first,
                function,
                budget,
            )?;
            rows.push((number, Row::Match, range.clone()));
            after = number.saturating_add(scan.query.after).saturating_add(1);
            in_body = whole;
        } else if number < after || (in_body && !blank) {
            // Git for Windows omits a terminal empty line from trailing
            // function context. Selected lines above are never suppressed.
            if cfg!(windows) && offset == data.len() && raw == b"\n" {
                break;
            }
            // Defer blank lines until a following body line confirms
            // they are internal. Explicit -A context is unconditional.
            if in_body {
                leading(&mut rows, data, number, range.start, 0, None, budget)?;
            }
            charge(budget, size_of::<Line>())?;
            rows.push((number, Row::Context, range.clone()));
        }
        if is_header {
            header = Some((number, range));
            start = preamble;
        }
        if blank || is_header {
            preamble = number + 1;
        }
        if hits.peek().is_none() && !in_body && number + 1 >= after {
            break;
        }
    }
    Ok(rows)
}

/// Walk backwards only over lines being emitted, never past prior output.
/// A detached -p heading can precede the contiguous context window.
fn leading(
    rows: &mut Vec<ContextLine>,
    data: &[u8],
    number: usize,
    mut at: usize,
    first: usize,
    header: Option<&(usize, Range<usize>)>,
    budget: &mut usize,
) -> Result<(), Error> {
    let next = rows.last().map_or(0, |(n, _, _)| n + 1);
    if let Some((n, range)) = header
        && *n >= next
        && *n < first
    {
        charge(budget, size_of::<Line>())?;
        rows.push((*n, Row::Function, range.clone()));
    }
    let base = rows.len();
    for n in (first.max(next)..number).rev() {
        charge(budget, size_of::<Line>())?;
        let end = at - 1;
        at = data[..end].rfind_byte(b'\n').map_or(0, |i| i + 1);
        let kind = if header.is_some_and(|(h, _)| *h == n) {
            Row::Function
        } else {
            Row::Context
        };
        rows.push((n, kind, at..end));
    }
    rows[base..].reverse();
    Ok(())
}
