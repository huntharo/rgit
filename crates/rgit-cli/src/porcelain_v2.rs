use std::io::Write;

use rgit_core::{BranchStatus, StatusReport, TrackedStatus};

use crate::{Result, write_entry_path, write_quoted_path};

pub(crate) fn write_status(
    out: &mut impl Write,
    status: StatusReport,
    version_two: bool,
    nul: bool,
    color: bool,
    short: bool,
) -> Result<()> {
    if let Some(branch) = status.branch {
        if version_two {
            write_branch(out, branch, nul)?;
        } else {
            write_short_branch(out, branch, nul)?;
        }
    }
    for tracked in status.tracked {
        if version_two {
            write_tracked(out, &tracked, nul)?;
        } else {
            let mut entry = tracked.entry.clone();
            // Short format distinguishes dirty-only submodules; porcelain does not.
            if let Some(flags) = tracked
                .submodule
                .filter(|_| short && entry.worktree == b'M')
                && !flags.commit_changed
            {
                if flags.modified {
                    entry.worktree = b'm';
                } else if flags.untracked {
                    entry.worktree = b'?';
                }
            }
            let entry = &entry;
            if color {
                use crate::terminal::paint;
                paint(
                    out,
                    (entry.index != b' ').then_some(b"\x1b[32m"),
                    &[entry.index],
                )?;
                paint(
                    out,
                    (entry.worktree != b' ').then_some(b"\x1b[31m"),
                    &[entry.worktree],
                )?;
                out.write_all(b" ")?;
            } else {
                out.write_all(&[entry.index, entry.worktree, b' '])?;
            }
            if let Some(rename) = &tracked.rename {
                if nul {
                    write_entry_path(out, &entry.path, true, false)?;
                    write_entry_path(out, &rename.from, true, false)?;
                } else {
                    write_quoted_path(out, &rename.from, false, true)?;
                    out.write_all(b" -> ")?;
                    write_entry_path(out, &entry.path, false, true)?;
                }
            } else {
                write_entry_path(out, &entry.path, nul, true)?;
            }
        }
    }
    for (marker, paths) in [(b'?', status.untracked), (b'!', status.ignored)] {
        for path in paths {
            let prefix = [marker, marker, b' '];
            crate::terminal::paint(
                out,
                color.then_some(b"\x1b[31m"),
                &prefix[usize::from(version_two)..],
            )?;
            write_entry_path(out, &path, nul, !version_two)?;
        }
    }
    Ok(())
}

fn write_branch(out: &mut impl Write, branch: BranchStatus, nul: bool) -> Result<()> {
    let end = [if nul { 0 } else { b'\n' }];
    out.write_all(b"# branch.oid ")?;
    match branch.id {
        Some(id) => write!(out, "{id}")?,
        None => out.write_all(b"(initial)")?,
    }
    out.write_all(&end)?;
    out.write_all(b"# branch.head ")?;
    out.write_all(branch.name.as_deref().unwrap_or(b"(detached)"))?;
    out.write_all(&end)?;
    if let Some(upstream) = branch.upstream {
        out.write_all(b"# branch.upstream ")?;
        out.write_all(&upstream)?;
        out.write_all(&end)?;
    }
    if let Some((ahead, behind)) = branch.ahead_behind {
        write!(out, "# branch.ab +{ahead} -{behind}")?;
        out.write_all(&end)?;
    }
    Ok(())
}

fn write_short_branch(out: &mut impl Write, branch: BranchStatus, nul: bool) -> Result<()> {
    out.write_all(b"## ")?;
    match branch.name {
        None => out.write_all(b"HEAD (no branch)")?,
        Some(name) => {
            if branch.id.is_none() {
                out.write_all(b"No commits yet on ")?;
            }
            out.write_all(&name)?;
            if let Some(upstream) = branch.upstream {
                out.write_all(b"...")?;
                out.write_all(&upstream)?;
                match branch.ahead_behind {
                    None => out.write_all(b" [gone]")?,
                    Some((0, 0)) => {}
                    Some((ahead, 0)) => write!(out, " [ahead {ahead}]")?,
                    Some((0, behind)) => write!(out, " [behind {behind}]")?,
                    Some((ahead, behind)) => write!(out, " [ahead {ahead}, behind {behind}]")?,
                }
            }
        }
    }
    out.write_all(&[if nul { 0 } else { b'\n' }])?;
    Ok(())
}

fn write_tracked(out: &mut impl Write, tracked: &TrackedStatus, nul: bool) -> Result<()> {
    let code = |byte| char::from(if byte == b' ' { b'.' } else { byte });
    let (x, y) = (code(tracked.entry.index), code(tracked.entry.worktree));
    let sub = tracked.submodule.map_or_else(
        || "N...".to_string(),
        |flags| {
            let mark = |set: bool, c: char| if set { c } else { '.' };
            format!(
                "S{}{}{}",
                mark(flags.commit_changed, 'C'),
                mark(flags.modified, 'M'),
                mark(flags.untracked, 'U')
            )
        },
    );
    if let Some([base, ours, theirs]) = tracked.stages {
        write!(
            out,
            "u {x}{y} {sub} {:06o} {:06o} {:06o} {:06o} {} {} {} ",
            base.mode, ours.mode, theirs.mode, tracked.worktree_mode, base.id, ours.id, theirs.id
        )?;
    } else {
        let kind = if tracked.rename.is_some() { '2' } else { '1' };
        write!(
            out,
            "{kind} {x}{y} {sub} {:06o} {:06o} {:06o} {} {} ",
            tracked.head.mode,
            tracked.index.mode,
            tracked.worktree_mode,
            tracked.head.id,
            tracked.index.id
        )?;
    }
    if let Some(rename) = &tracked.rename {
        write!(out, "R{} ", rename.score)?;
        write_quoted_path(out, &tracked.entry.path, nul, false)?;
        out.write_all(&[if nul { 0 } else { b'\t' }])?;
        write_entry_path(out, &rename.from, nul, false)?;
    } else {
        write_entry_path(out, &tracked.entry.path, nul, false)?;
    }
    Ok(())
}
