//! Line-oriented add and clean menus. The selection indexes the displayed
//! native paths, never a pathspec parsed back out of terminal output.
use std::{
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    path::Path,
};

use rgit_core::{
    BStr, DiffSource, Error, Repository, StatusOptions, UntrackedMode,
    write::{AddOptions, ApplyTarget, LocalRepository},
};

use crate::{Result, pathspec_arguments, worktree_prefix, write_quoted_path};

fn prompt(
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
) -> io::Result<Option<String>> {
    write!(out, "{label} ")?;
    out.flush()?;
    let mut line = String::new();
    if input.take(8193).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.len() > 8192 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interactive response too long",
        ));
    }
    Ok(Some(line.trim().to_owned()))
}

fn list(paths: &[&[u8]], selected: &[bool], out: &mut impl Write) -> io::Result<()> {
    for (i, path) in paths.iter().enumerate() {
        let mark = if selected.get(i) == Some(&true) {
            '*'
        } else {
            ' '
        };
        write!(out, "{mark} {:>3}: ", i + 1)?;
        write_quoted_path(out, path, false, false)?;
        writeln!(out)?;
    }
    Ok(())
}

fn range(token: &str, paths: &[&[u8]]) -> Option<std::ops::Range<usize>> {
    if token == "*" {
        return Some(0..paths.len());
    }
    if token.is_empty() {
        return None;
    }
    if !token.starts_with(|c: char| c.is_ascii_digit()) {
        let mut hits = paths
            .iter()
            .enumerate()
            .filter(|(_, path)| path.starts_with(token.as_bytes()));
        let (i, _) = hits.next()?;
        return hits.next().is_none().then_some(i..i + 1);
    }
    let (a, b) = token.split_once('-').unwrap_or((token, token));
    let from = a.parse::<usize>().ok()?.checked_sub(1)?;
    let end = if b.is_empty() {
        paths.len()
    } else {
        b.parse().ok()?
    };
    (from < end && end <= paths.len()).then_some(from..end)
}

fn choose(
    paths: &[&[u8]],
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    single: bool,
) -> io::Result<Vec<bool>> {
    let mut selected = vec![false; paths.len()];
    while !paths.is_empty() {
        list(paths, &selected, out)?;
        let Some(line) = prompt(input, out, label)? else {
            selected.fill(false);
            break;
        };
        if line.is_empty() {
            break;
        }
        for token in line.split([',', ' ', '\t']).filter(|s| !s.is_empty()) {
            let remove = token.strip_prefix('-');
            if let Some(span) = range(remove.unwrap_or(token), paths) {
                if single {
                    if span.len() == 1 && remove.is_none() {
                        selected[span.start] = true;
                        return Ok(selected);
                    }
                    writeln!(out, "Select one path.")?;
                    continue;
                }
                selected[span].fill(remove.is_none());
            } else {
                writeln!(out, "Invalid selection: {token}")?;
            }
        }
    }
    Ok(selected)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Update,
    Revert,
    Add,
    Patch,
    Diff,
}

pub(crate) fn add(
    repo: &Repository,
    directory: &Path,
    args: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let mut input = crate::runner::stdin();
    let specs = pathspec_arguments(repo, &worktree_prefix(repo, directory)?, args)?;
    let mut show = true;
    loop {
        let report = repo.status_report_paths(
            StatusOptions {
                untracked: UntrackedMode::All,
                ..Default::default()
            },
            &specs,
        )?;
        if show {
            writeln!(out, "    staged / unstaged    path")?;
            for (i, row) in report.tracked.iter().enumerate() {
                write!(
                    out,
                    "{:>3}: {} / {}    ",
                    i + 1,
                    row.entry.index as char,
                    row.entry.worktree as char
                )?;
                write_quoted_path(out, &row.entry.path, false, false)?;
                writeln!(out)?;
            }
            show = false;
        }
        writeln!(
            out,
            "1: status  2: update  3: revert  4: add untracked  5: patch  6: diff  7: quit  8: help"
        )?;
        let Some(cmd) = prompt(&mut input, out, "What now>")? else {
            break;
        };
        let (action, label) = match cmd.as_str() {
            "1" | "s" | "status" => {
                show = true;
                continue;
            }
            "2" | "u" | "update" => (Action::Update, "Update>>"),
            "3" | "r" | "revert" => (Action::Revert, "Revert>>"),
            "4" | "a" | "add" | "add untracked" => (Action::Add, "Add untracked>>"),
            "5" | "p" | "patch" => (Action::Patch, "Patch update>>"),
            "6" | "d" | "diff" => (Action::Diff, "Review diff>"),
            "7" | "q" | "quit" => break,
            _ => {
                writeln!(
                    out,
                    "Use a command number or its first letter. Select paths with numbers, ranges, or *."
                )?;
                continue;
            }
        };
        let paths: Vec<&[u8]> = if action == Action::Add {
            report.untracked.iter().map(Vec::as_slice).collect()
        } else {
            report
                .tracked
                .iter()
                .filter(|row| {
                    if matches!(action, Action::Revert | Action::Diff) {
                        row.entry.index != b' '
                    } else {
                        row.entry.worktree != b' '
                    }
                })
                .map(|row| row.entry.path.as_slice())
                .collect()
        };
        let chosen = choose(&paths, &mut input, out, label, action == Action::Diff)?;
        let literals: Vec<_> = paths
            .into_iter()
            .zip(chosen)
            .filter(|(_, yes)| *yes)
            .map(|(path, _)| [b":(literal)".as_slice(), path].concat())
            .collect();
        if literals.is_empty() {
            continue;
        }
        match action {
            Action::Revert => {
                LocalRepository::discover_ergonomics(directory)?.reset_paths(&literals, b"HEAD")?
            }
            Action::Patch => repo.interactive_patch(
                DiffSource::IndexToWorktree,
                &literals,
                ApplyTarget::Index,
                false,
                &mut input,
                out,
            )?,
            Action::Diff => out.write_all(
                &repo
                    .diff_selected(DiffSource::HeadToIndex, &literals, true)?
                    .1,
            )?,
            Action::Add | Action::Update => {
                let paths = literals.iter().map(BStr::new).collect::<Vec<_>>();
                repo.add_with_options(
                    &paths,
                    AddOptions {
                        update: action == Action::Update,
                        resolve_unmerged: true,
                        ..Default::default()
                    },
                )?;
            }
        }
    }
    Ok(0)
}

pub(crate) fn clean(
    repo: &Repository,
    paths: &[Vec<u8>],
    prefix: &[u8],
    out: &mut impl Write,
) -> std::result::Result<Vec<bool>, Error> {
    let mut input = crate::runner::stdin();
    let mut keep = vec![true; paths.len()];
    let start = prefix.len() + usize::from(!prefix.is_empty());
    loop {
        let visible: Vec<_> = paths
            .iter()
            .zip(&keep)
            .filter(|(_, yes)| **yes)
            .map(|(p, _)| &p[start..])
            .collect();
        if visible.is_empty() {
            break;
        }
        writeln!(out, "Would remove the following items:")?;
        list(&visible, &[], out)?;
        writeln!(
            out,
            "1: clean  2: filter by pattern  3: select by numbers  4: ask each  5: quit  6: help"
        )?;
        let cmd = prompt(&mut input, out, "What now>")?;
        let (choices, finish) = match cmd.as_deref() {
            Some("1" | "c" | "clean") => break,
            Some("2" | "f" | "filter by pattern") => {
                let mut choices = vec![true; visible.len()];
                loop {
                    let Some(line) = prompt(&mut input, out, "Input ignore patterns>>")? else {
                        return Ok(vec![false; paths.len()]);
                    };
                    if line.is_empty() {
                        break;
                    }
                    let patterns = line.split_whitespace().collect::<Vec<_>>().join("\n");
                    let excluded = repo.clean_exclusions(&visible, patterns.as_bytes())?;
                    for (slot, skip) in choices.iter_mut().zip(excluded) {
                        *slot &= !skip;
                    }
                    let remaining: Vec<_> = visible
                        .iter()
                        .zip(&choices)
                        .filter_map(|(path, yes)| yes.then_some(*path))
                        .collect();
                    if remaining.is_empty() {
                        break;
                    }
                    list(&remaining, &[], out)?;
                }
                (choices, false)
            }
            Some("3" | "s" | "select by numbers") => (
                choose(&visible, &mut input, out, "Select items to delete>>", false)?,
                false,
            ),
            Some("4" | "a" | "ask each") => {
                let mut choices = Vec::new();
                for path in visible {
                    write!(out, "Remove ")?;
                    write_quoted_path(out, path, false, false)?;
                    let answer = prompt(&mut input, out, "[y/N]?")?;
                    choices.push(answer.is_some_and(|s| {
                        s.eq_ignore_ascii_case("y") || s.eq_ignore_ascii_case("yes")
                    }));
                }
                (choices, true)
            }
            None | Some("5" | "q" | "quit") => {
                keep.fill(false);
                break;
            }
            _ => {
                writeln!(
                    out,
                    "Select a command by number or initial. Only clean and ask each approve removal."
                )?;
                continue;
            }
        };
        for (slot, choice) in keep.iter_mut().filter(|yes| **yes).zip(choices) {
            *slot = choice;
        }
        if finish {
            break;
        }
    }
    Ok(keep)
}
