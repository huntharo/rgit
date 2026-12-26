use std::io::{BufRead, Read, Write};

use super::{FilePatch, Hunk, Line};
use crate::{Error, diff::patch_path};

enum Change {
    Whole,
    Mode,
    Hunk(Hunk),
}

pub(crate) fn select(
    patches: Vec<FilePatch>,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Vec<FilePatch>, Error> {
    let mut selected = Vec::new();
    for mut patch in patches {
        let old = patch.old.as_deref();
        let new = patch.new.as_deref();
        let path = old.or(new).ok_or_else(super::invalid)?;
        let mut changes = Vec::new();
        if old != new {
            changes.push(Change::Whole);
        } else {
            if patch.old_mode != patch.new_mode || patch.hunks.is_empty() {
                changes.push(Change::Mode);
            }
            changes.extend(
                std::mem::take(&mut patch.hunks)
                    .into_iter()
                    .map(Change::Hunk),
            );
        }
        let mut decisions = vec![None; changes.len()];
        let mut current = 0;
        let mut quit = false;
        let mut command = Vec::new();
        while current < changes.len() {
            display(out, path, &patch, &changes[current])?;
            write!(
                out,
                "({}/{}) Apply this change [y,n,q,a,d,s,k,j,?]? ",
                current + 1,
                changes.len()
            )?;
            out.flush()?;
            command.clear();
            if input.take(256).read_until(b'\n', &mut command)? == 0 {
                quit = true;
                break;
            }
            if command.len() == 256 && !command.ends_with(b"\n") {
                return Err(Error::UnsupportedCapability(
                    "interactive patch input too long",
                ));
            }
            match command.trim_ascii() {
                answer @ (b"y" | b"n" | b"a" | b"d") => {
                    let apply = matches!(answer, b"y" | b"a");
                    if matches!(answer, b"a" | b"d") {
                        for decision in &mut decisions[current..] {
                            decision.get_or_insert(apply);
                        }
                    } else {
                        decisions[current] = Some(apply);
                    }
                    current = (current + 1..changes.len())
                        .chain(0..current)
                        .find(|&index| decisions[index].is_none())
                        .unwrap_or(changes.len());
                }
                b"q" => {
                    quit = true;
                    break;
                }
                b"j" | b"k" => {
                    let next = if command.trim_ascii() == b"j" {
                        decisions[current + 1..]
                            .iter()
                            .position(Option::is_none)
                            .map(|offset| current + 1 + offset)
                    } else {
                        decisions[..current].iter().rposition(Option::is_none)
                    };
                    if let Some(next) = next {
                        current = next;
                    } else {
                        writeln!(out, "No undecided change in that direction.")?;
                    }
                }
                b"s" => {
                    let parts = match &changes[current] {
                        Change::Hunk(hunk) => split(hunk),
                        Change::Whole | Change::Mode => Vec::new(),
                    };
                    if parts.is_empty() {
                        writeln!(out, "This change cannot be split.")?;
                    } else {
                        decisions.splice(
                            current..=current,
                            std::iter::repeat_n(decisions[current], parts.len()),
                        );
                        changes.splice(current..=current, parts.into_iter().map(Change::Hunk));
                    }
                }
                _ => writeln!(
                    out,
                    "y apply, n skip, q quit, a apply rest of file, d skip rest of file, s split, k previous undecided, j next undecided, ? help"
                )?,
            }
        }
        if decisions.contains(&Some(true)) {
            let mut keep_mode = false;
            for (change, decision) in changes.into_iter().zip(decisions) {
                if decision == Some(true) {
                    match change {
                        Change::Whole | Change::Mode => keep_mode = true,
                        Change::Hunk(hunk) => patch.hunks.push(hunk),
                    }
                }
            }
            if !keep_mode {
                patch.new_mode = patch.old_mode;
            }
            selected.push(patch);
        }
        if quit {
            break;
        }
    }
    Ok(selected)
}

fn display(
    out: &mut impl Write,
    path: &[u8],
    patch: &FilePatch,
    change: &Change,
) -> Result<(), Error> {
    out.write_all(&patch_path(b"", path))?;
    out.write_all(b"\n")?;
    match change {
        Change::Whole => {
            writeln!(
                out,
                "{}",
                if patch.old.is_none() {
                    "new file"
                } else {
                    "deleted file"
                }
            )?;
            for hunk in &patch.hunks {
                display_hunk(out, hunk)?;
            }
        }
        Change::Mode => {
            writeln!(
                out,
                "mode {:06o} => {:06o}",
                patch.old_mode.unwrap_or(0),
                patch.new_mode.unwrap_or(0)
            )?;
        }
        Change::Hunk(hunk) => display_hunk(out, hunk)?,
    }
    Ok(())
}

fn display_hunk(out: &mut impl Write, hunk: &Hunk) -> Result<(), Error> {
    let old = hunk.body.count.old_lines();
    let new = hunk.body.count.new_lines();
    writeln!(
        out,
        "@@ -{},{} +{},{} @@",
        hunk.old + usize::from(old > 0),
        old,
        hunk.new + usize::from(new > 0),
        new
    )?;
    for line in hunk.body.lines() {
        out.write_all(&[line.kind])?;
        // Keep repository-controlled escape sequences out of the terminal.
        let mut pending = line.content;
        while let Some(i) = pending
            .iter()
            .position(|&byte| byte.is_ascii_control() && byte != b'\n' && byte != b'\t')
        {
            out.write_all(&pending[..i])?;
            write!(out, "\\x{:02x}", pending[i])?;
            pending = &pending[i + 1..];
        }
        out.write_all(pending)?;
        if !line.content.ends_with(b"\n") {
            out.write_all(b"\n\\ No newline at end of file\n")?;
        }
    }
    Ok(())
}

fn split(hunk: &Hunk) -> Vec<Hunk> {
    let mut boundaries = Vec::new();
    let mut last_change = None;
    let lines: Vec<Line<'_>> = hunk.body.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if line.kind != b' ' {
            if let Some(previous) = last_change
                && i > previous + 1
            {
                boundaries.push(previous + 1 + (i - previous - 1) / 2);
            }
            last_change = Some(i);
        }
    }
    if boundaries.is_empty() {
        return Vec::new();
    }
    boundaries.push(lines.len());
    let (mut start, mut old, mut new) = (0, hunk.old, hunk.new);
    let mut parts = Vec::with_capacity(boundaries.len());
    for end in boundaries {
        let lines = &lines[start..end];
        parts.push(Hunk {
            header: Vec::new(),
            number: 0,
            old,
            new,
            body: lines.iter().copied().collect(),
        });
        old += lines.iter().filter(|line| line.kind != b'+').count();
        new += lines.iter().filter(|line| line.kind != b'-').count();
        start = end;
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn splitting_preserves_coordinates_and_applied_bytes() -> Result<(), Error> {
        for gap in 1..=6 {
            let mut patch = format!(
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1,{} +1,{} @@\n-first\n+FIRST\n",
                gap + 2, gap + 3,
            ).into_bytes();
            for _ in 0..gap {
                patch.extend_from_slice(b" context\n");
            }
            patch.extend_from_slice(b"-last\n+LAST\n+extra\n");
            let patches = super::super::parse(&patch, 1, false)?;
            let old = [b"first\n".as_slice(), &b"context\n".repeat(gap), b"last\n"].concat();
            let complete = patches[0].edit(&old, b"file")?;
            let mut output = Vec::new();
            let mut input = Cursor::new(b"s\na\n");
            let selected = select(patches.clone(), &mut input, &mut output)?;
            assert_eq!(selected[0].edit(&old, b"file")?, complete);
            let mut input = Cursor::new(b"s\nn\ny\n");
            let selected = select(patches, &mut input, &mut output)?;
            assert_eq!(
                selected[0].edit(&old, b"file")?,
                [
                    b"first\n".as_slice(),
                    &b"context\n".repeat(gap),
                    b"LAST\nextra\n",
                ]
                .concat()
            );
        }
        Ok(())
    }
}
