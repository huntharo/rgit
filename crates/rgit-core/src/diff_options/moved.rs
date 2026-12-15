//! Moved-line detection for `diff --color-moved`.
//!
//! A removed line is moved when the same content is added elsewhere in the
//! patch, and an added line when the same content is removed elsewhere. The
//! block modes group consecutive moved lines greedily: a block continues
//! while at least one of its opposite-side source runs continues line by
//! line. Blocks with fewer than 20 alphanumeric bytes are not reported.
//! Modes follow the public git-diff manual.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::Error;

/// The `--color-moved` mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMoved {
    #[default]
    No,
    Plain,
    Blocks,
    Zebra,
    DimmedZebra,
}

impl ColorMoved {
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        Ok(match value.to_ascii_lowercase().as_slice() {
            b"no" | b"false" | b"off" => Self::No,
            b"default" | b"zebra" | b"true" | b"yes" | b"on" => Self::Zebra,
            b"plain" => Self::Plain,
            b"blocks" => Self::Blocks,
            b"dimmed-zebra" | b"dimmed_zebra" => Self::DimmedZebra,
            _ => return Err(Error::UnsupportedCapability("unknown --color-moved mode")),
        })
    }
}

/// The `--color-moved-ws` / `diff.colorMovedWS` whitespace-handling flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorMovedWs {
    pub ignore_space_at_eol: bool,
    pub ignore_space_change: bool,
    pub ignore_all_space: bool,
    pub allow_indentation_change: bool,
}

impl ColorMovedWs {
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        let mut ws = Self::default();
        for token in value.split(|&b| b == b',') {
            let token = token.trim_ascii().to_ascii_lowercase();
            match token.as_slice() {
                b"no" => ws = Self::default(),
                b"ignore-space-at-eol" => ws.ignore_space_at_eol = true,
                b"ignore-space-change" => ws.ignore_space_change = true,
                b"ignore-all-space" => ws.ignore_all_space = true,
                b"allow-indentation-change" => ws.allow_indentation_change = true,
                _ => {
                    return Err(Error::UnsupportedCapability(
                        "unknown --color-moved-ws mode",
                    ));
                }
            }
        }
        if ws.allow_indentation_change
            && (ws.ignore_space_at_eol || ws.ignore_space_change || ws.ignore_all_space)
        {
            return Err(Error::UnsupportedCapability(
                "color-moved-ws: allow-indentation-change cannot be combined with other whitespace modes",
            ));
        }
        Ok(ws)
    }
}

/// How one moved patch line is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovedLine {
    /// The line was added (`+`); otherwise removed (`-`).
    pub added: bool,
    /// The alternative color of an adjacent block (zebra modes).
    pub alternative: bool,
    /// An uninteresting interior line (dimmed-zebra).
    pub dimmed: bool,
}

const MINIMUM_ALNUM: usize = 20;
/// Bound the candidate work so adversarial repeated lines stay linear-ish.
const CANDIDATE_LIMIT: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    Added,
    Removed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndentDelta<'a> {
    Same,
    Added(&'a [u8]),
    Removed(&'a [u8]),
}

fn is_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r')
}

fn leading_indent(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
        .count();
    &line[..end]
}

fn indent_delta<'a>(source: &'a [u8], target: &'a [u8]) -> Option<IndentDelta<'a>> {
    if source == target {
        Some(IndentDelta::Same)
    } else if let Some(extra) = target.strip_prefix(source) {
        Some(IndentDelta::Added(extra))
    } else {
        source.strip_prefix(target).map(IndentDelta::Removed)
    }
}

fn normalize_ws(line: &[u8], ws: ColorMovedWs) -> Cow<'_, [u8]> {
    if ws.allow_indentation_change {
        let indent = leading_indent(line);
        return Cow::Borrowed(&line[indent.len()..]);
    }
    if ws.ignore_all_space {
        let stripped: Vec<u8> = line.iter().copied().filter(|&b| !is_ws(b)).collect();
        return Cow::Owned(stripped);
    }
    if ws.ignore_space_change {
        let trimmed = trim_trailing_ws(line);
        let mut out = Vec::with_capacity(trimmed.len());
        let mut in_space = false;
        for &byte in trimmed {
            if is_ws(byte) {
                if !in_space {
                    out.push(b' ');
                    in_space = true;
                }
            } else {
                out.push(byte);
                in_space = false;
            }
        }
        return Cow::Owned(out);
    }
    if ws.ignore_space_at_eol {
        return Cow::Borrowed(trim_trailing_ws(line));
    }
    Cow::Borrowed(line)
}

fn trim_trailing_ws(mut line: &[u8]) -> &[u8] {
    while let Some(&last) = line.last() {
        if is_ws(last) {
            line = &line[..line.len() - 1];
        } else {
            break;
        }
    }
    line
}

/// Classify every line of `patch` (split after each `\n`) with exact whitespace.
pub fn classify(patch: &[u8], mode: ColorMoved) -> Vec<Option<MovedLine>> {
    classify_with_ws(patch, mode, ColorMovedWs::default())
}

/// Classify every line of `patch` (split after each `\n`) honoring `--color-moved-ws`.
pub fn classify_with_ws(
    patch: &[u8],
    mode: ColorMoved,
    ws: ColorMovedWs,
) -> Vec<Option<MovedLine>> {
    let lines: Vec<&[u8]> = patch.split_inclusive(|&b| b == b'\n').collect();
    let mut result = vec![None; lines.len()];
    if mode == ColorMoved::No {
        return result;
    }
    let mut signs = vec![None; lines.len()];
    let mut in_hunk = false;
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with(b"diff ") {
            in_hunk = false;
        } else if line.starts_with(b"@@") {
            in_hunk = true;
        } else if in_hunk {
            signs[index] = match line.first() {
                Some(b'+') => Some(Sign::Added),
                Some(b'-') => Some(Sign::Removed),
                _ => None,
            };
        }
    }
    let content = |index: usize| {
        let line = &lines[index][1..];
        line.strip_suffix(b"\n").unwrap_or(line)
    };
    let keys: Vec<Option<Cow<'_, [u8]>>> = signs
        .iter()
        .enumerate()
        .map(|(index, sign)| sign.map(|_| normalize_ws(content(index), ws)))
        .collect();
    let key = |index: usize| keys[index].as_deref().unwrap_or(&[]);
    let mut added: HashMap<&[u8], Vec<usize>> = HashMap::new();
    let mut removed: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (index, sign) in signs.iter().enumerate() {
        match sign {
            Some(Sign::Added) => added.entry(key(index)).or_default().push(index),
            Some(Sign::Removed) => removed.entry(key(index)).or_default().push(index),
            None => {}
        }
    }
    let opposite = |sign: Sign, index: usize| -> &[usize] {
        let map = match sign {
            Sign::Added => &removed,
            Sign::Removed => &added,
        };
        map.get(key(index)).map_or(&[], Vec::as_slice)
    };
    let line_delta = |index: usize, opp: usize| -> Option<Option<IndentDelta<'_>>> {
        if !ws.allow_indentation_change {
            return Some(None);
        }
        if key(index).is_empty() {
            return Some(None);
        }
        indent_delta(leading_indent(content(index)), leading_indent(content(opp))).map(Some)
    };
    let mark = |sign: Sign| MovedLine {
        added: sign == Sign::Added,
        alternative: false,
        dimmed: false,
    };
    if mode == ColorMoved::Plain {
        for (index, sign) in signs.iter().enumerate() {
            if let Some(sign) = *sign
                && opposite(sign, index)
                    .iter()
                    .any(|&opp| line_delta(index, opp).is_some())
            {
                result[index] = Some(mark(sign));
            }
        }
        return result;
    }

    // Greedy blocks: (start, end exclusive, sign).
    let mut blocks: Vec<(usize, usize, Sign)> = Vec::new();
    let mut current: Option<(usize, Sign)> = None;
    let mut candidates: Vec<(usize, Option<IndentDelta<'_>>)> = Vec::new();
    for index in 0..lines.len() {
        let Some(sign) = signs[index] else {
            if let Some((start, sign)) = current.take() {
                blocks.push((start, index, sign));
            }
            continue;
        };
        if let Some((start, block_sign)) = current {
            if block_sign == sign {
                let next: Vec<(usize, Option<IndentDelta<'_>>)> = candidates
                    .iter()
                    .filter_map(|&(candidate, prev_delta)| {
                        let follow = candidate + 1;
                        if !(follow < lines.len()
                            && signs[follow].is_some_and(|s| s != sign)
                            && key(follow) == key(index))
                        {
                            return None;
                        }
                        if !ws.allow_indentation_change {
                            return Some((follow, None));
                        }
                        let new_delta = line_delta(index, follow)?;
                        match (prev_delta, new_delta) {
                            (None, d) => Some((follow, d)),
                            (Some(p), None) => Some((follow, Some(p))),
                            (Some(p), Some(d)) if p == d => Some((follow, Some(p))),
                            _ => None,
                        }
                    })
                    .collect();
                if !next.is_empty() {
                    candidates = next;
                    continue;
                }
            }
            blocks.push((start, index, block_sign));
            current = None;
        }
        let matches: Vec<(usize, Option<IndentDelta<'_>>)> = opposite(sign, index)
            .iter()
            .copied()
            .filter_map(|opp| line_delta(index, opp).map(|delta| (opp, delta)))
            .take(CANDIDATE_LIMIT)
            .collect();
        if !matches.is_empty() {
            candidates = matches;
            current = Some((index, sign));
        }
    }
    if let Some((start, sign)) = current {
        blocks.push((start, lines.len(), sign));
    }
    blocks.retain(|&(start, end, _)| {
        (start..end)
            .map(|index| {
                content(index)
                    .iter()
                    .filter(|b| b.is_ascii_alphanumeric())
                    .count()
            })
            .sum::<usize>()
            >= MINIMUM_ALNUM
    });
    let zebra = matches!(mode, ColorMoved::Zebra | ColorMoved::DimmedZebra);
    let mut previous: Option<(usize, Sign, bool)> = None;
    for (position, &(start, end, sign)) in blocks.iter().enumerate() {
        let adjacent_before =
            previous.is_some_and(|(last_end, last_sign, _)| last_end == start && last_sign == sign);
        let alternative = zebra && adjacent_before && previous.is_some_and(|(_, _, alt)| !alt);
        let adjacent_after = blocks
            .get(position + 1)
            .is_some_and(|&(next, _, next_sign)| next == end && next_sign == sign);
        for (offset, slot) in result[start..end].iter_mut().enumerate() {
            let index = start + offset;
            let border =
                (index == start && adjacent_before) || (index + 1 == end && adjacent_after);
            *slot = Some(MovedLine {
                added: sign == Sign::Added,
                alternative,
                dimmed: mode == ColorMoved::DimmedZebra && !border,
            });
        }
        previous = Some((end, sign, alternative));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styles(patch: &str, mode: ColorMoved) -> Vec<Option<(bool, bool, bool)>> {
        classify(patch.as_bytes(), mode)
            .into_iter()
            .map(|line| line.map(|l| (l.added, l.alternative, l.dimmed)))
            .collect()
    }

    const SWAP: &str = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,6 +1,6 @@\n head\n-alpha line number one here\n-alpha line number two here\n-beta line number one here\n-beta line number two here\n k1\n+beta line number one here\n+beta line number two here\n k2\n+alpha line number one here\n+alpha line number two here\n";

    #[test]
    fn zebra_alternates_adjacent_blocks() {
        let found = styles(SWAP, ColorMoved::Zebra);
        assert_eq!(found[5], Some((false, false, false)));
        assert_eq!(found[6], Some((false, false, false)));
        assert_eq!(found[7], Some((false, true, false)));
        assert_eq!(found[8], Some((false, true, false)));
        assert_eq!(found[10], Some((true, false, false)));
        assert_eq!(found[13], Some((true, false, false)));
        assert_eq!(found[4], None);
    }

    #[test]
    fn dimmed_zebra_keeps_block_borders_bright() {
        let found = styles(SWAP, ColorMoved::DimmedZebra);
        assert_eq!(found[5], Some((false, false, true)));
        assert_eq!(found[6], Some((false, false, false)));
        assert_eq!(found[7], Some((false, true, false)));
        assert_eq!(found[8], Some((false, true, true)));
        assert_eq!(found[10], Some((true, false, true)));
    }

    #[test]
    fn blocks_drop_short_moves_but_plain_keeps_them() {
        let patch = "@@ -1,3 +1,3 @@\n head\n-ab\n k1\n+ab\n";
        assert_eq!(styles(patch, ColorMoved::Zebra), vec![None; 5]);
        assert_eq!(styles(patch, ColorMoved::Blocks), vec![None; 5]);
        let plain = styles(patch, ColorMoved::Plain);
        assert_eq!(plain[2], Some((false, false, false)));
        assert_eq!(plain[4], Some((true, false, false)));
        assert_eq!(styles(patch, ColorMoved::No), vec![None; 5]);
    }

    #[test]
    fn modes_parse_like_git() {
        assert_eq!(ColorMoved::parse(b"default").ok(), Some(ColorMoved::Zebra));
        assert_eq!(
            ColorMoved::parse(b"dimmed_zebra").ok(),
            Some(ColorMoved::DimmedZebra)
        );
        assert_eq!(ColorMoved::parse(b"no").ok(), Some(ColorMoved::No));
        assert!(ColorMoved::parse(b"sideways").is_err());
    }
}
