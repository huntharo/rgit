//! `rgit status`: argument resolution, pathspecs and Git's long human format.
//!
//! Porcelain output stays repository-relative. Short and long output show
//! paths relative to the current directory unless `status.relativePaths` is
//! false, matching Git.

use std::{ffi::OsString, io::Write, path::Path};

use clap::Args;
use rgit_core::{
    BStr, BranchStatus, Repository, StatusReport, TrackedStatus, UntrackedMode,
    pathspec::{Pathspec, PathspecItem},
    status_long::{LongStatusContext, Operation, RebaseProgress},
};

use crate::{Result, os_bytes, porcelain_v2, repo_relative, worktree_prefix, write_quoted_path};

#[derive(Args)]
pub(crate) struct StatusArgs {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long, num_args = 0..=1, default_missing_value = "v1", require_equals = true)]
    porcelain: Option<String>,
    #[arg(short = 's', long, overrides_with = "long")]
    short: bool,
    #[arg(long, overrides_with = "short")]
    long: bool,
    #[arg(short = 'b', long, overrides_with = "no_branch")]
    branch: bool,
    #[arg(long, overrides_with = "branch")]
    no_branch: bool,
    #[arg(long)]
    ignored: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long)]
    no_renames: bool,
    #[arg(short = 'u', long, num_args = 0..=1, default_missing_value = "all", require_equals = false)]
    untracked_files: Option<String>,
    #[arg(long, overrides_with = "no_ahead_behind")]
    ahead_behind: bool,
    #[arg(long, overrides_with = "ahead_behind")]
    no_ahead_behind: bool,
    #[arg(long, overrides_with = "no_show_stash")]
    show_stash: bool,
    #[arg(long, overrides_with = "show_stash")]
    no_show_stash: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "all", require_equals = true)]
    ignore_submodules: Option<String>,
    pathspec: Vec<OsString>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Long,
    Short,
    PorcelainV1,
    PorcelainV2,
}

pub(crate) fn run(
    args: StatusArgs,
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<()> {
    let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
    let config_value = |key: &str| -> Option<Vec<u8>> {
        let (section, name) = key.split_once('.')?;
        crate::external_git::setting(&settings, section.as_bytes(), None, name.as_bytes()).map(
            |setting| {
                setting
                    .entry
                    .value
                    .clone()
                    .unwrap_or_else(|| b"true".to_vec())
            },
        )
    };
    let config_bool = |key: &str| -> Option<bool> {
        config_value(key).map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_slice(),
                b"false" | b"no" | b"off" | b"0" | b""
            )
        })
    };
    let mut format = match args.porcelain.as_deref() {
        Some("v2" | "2") => Format::PorcelainV2,
        Some("v1" | "1") => Format::PorcelainV1,
        Some(_) => return Err("unsupported status porcelain version".into()),
        None if args.short => Format::Short,
        None if args.long => Format::Long,
        None if config_bool("status.short") == Some(true) => Format::Short,
        None => Format::Long,
    };
    if args.nul {
        match format {
            Format::Long if args.long => return Err("--long and -z are incompatible".into()),
            Format::Long => format = Format::PorcelainV1,
            _ => {}
        }
    }
    let untracked_setting = match &args.untracked_files {
        Some(value) => value.clone().into_bytes(),
        None => config_value("status.showuntrackedfiles").unwrap_or_else(|| b"normal".to_vec()),
    };
    let untracked = match untracked_setting.to_ascii_lowercase().as_slice() {
        b"no" | b"false" | b"off" | b"0" => UntrackedMode::None,
        b"normal" | b"true" | b"yes" | b"on" | b"1" => UntrackedMode::Normal,
        b"all" => UntrackedMode::All,
        _ => return Err("untracked-files must be no, normal or all".into()),
    };
    let branch = if args.no_branch {
        false
    } else {
        args.branch || config_bool("status.branch") == Some(true) && format == Format::Short
    };
    let ahead_behind = if args.no_ahead_behind {
        false
    } else if args.ahead_behind {
        true
    } else {
        config_bool("status.aheadbehind").unwrap_or(true)
    };
    let show_stash = if args.no_show_stash {
        false
    } else {
        args.show_stash || config_bool("status.showstash") == Some(true)
    };
    let rename_threshold = if args.no_renames {
        None
    } else {
        repo.status_rename_threshold()?
    };
    let prefix = if repo.work_dir().is_some() {
        worktree_prefix(repo, directory)?
    } else {
        Vec::new()
    };
    let pathspec = parse_pathspec(&prefix, &args.pathspec)?;
    let report = repo.status_report(rgit_core::StatusOptions {
        untracked,
        ignored: args.ignored,
        branch: branch || format == Format::Long,
        rename_threshold,
        pathspec,
        ignore_submodules: args
            .ignore_submodules
            .as_deref()
            .map(|value| rgit_core::submodule::IgnoreSubmodules::parse(value.as_bytes()))
            .transpose()?,
    })?;
    let color = matches!(format, Format::Long | Format::Short)
        && args
            .color
            .mode(b"status", directory, Some(repo), overrides)?
            .enabled();
    let relative = config_bool("status.relativepaths").unwrap_or(true);
    let display_prefix = if relative { prefix.as_slice() } else { b"" };
    match format {
        Format::Long => {
            let context = repo.long_status_context(show_stash)?;
            let hints = config_bool("advice.statushints").unwrap_or(true);
            Long {
                report: &report,
                context: &context,
                prefix: display_prefix,
                hints,
                color,
                ahead_behind,
                untracked: !matches!(untracked, UntrackedMode::None),
                show_stash,
            }
            .write(out)
        }
        Format::Short => porcelain_v2::write_status(
            out,
            report,
            porcelain_v2::Options {
                version_two: false,
                nul: args.nul,
                color,
                prefix: (!args.nul).then_some(display_prefix),
                ahead_behind,
                short: true,
            },
        ),
        Format::PorcelainV1 | Format::PorcelainV2 => porcelain_v2::write_status(
            out,
            report,
            porcelain_v2::Options {
                version_two: format == Format::PorcelainV2,
                nul: args.nul,
                color: false,
                prefix: None,
                ahead_behind,
                short: false,
            },
        ),
    }
}

/// Resolve pathspecs against the current directory. Supported magic:
/// `:(top)`/`:/`, `:(exclude)`/`:!`/`:^` and `:(literal)`.
pub(crate) fn parse_pathspec(prefix: &[u8], raw: &[OsString]) -> Result<Pathspec> {
    let mut items = Vec::with_capacity(raw.len());
    for argument in raw {
        let bytes = os_bytes(argument)?;
        let (mut top, mut exclude, mut literal) = (false, false, false);
        let mut rest: &[u8] = bytes.as_ref();
        if let Some(magic) = rest.strip_prefix(b":(") {
            let end = magic
                .iter()
                .position(|&byte| byte == b')')
                .ok_or("unterminated pathspec magic")?;
            for word in magic[..end].split(|&byte| byte == b',') {
                match word {
                    b"top" => top = true,
                    b"exclude" => exclude = true,
                    b"literal" => literal = true,
                    _ => {
                        return Err(format!(
                            "unsupported pathspec magic '{}'",
                            String::from_utf8_lossy(word)
                        )
                        .into());
                    }
                }
            }
            rest = &magic[end + 1..];
        } else if let Some(short) = rest.strip_prefix(b":") {
            let mut tail = short;
            loop {
                match tail.first() {
                    Some(b'/') => top = true,
                    Some(b'!' | b'^') => exclude = true,
                    Some(b':') => {
                        tail = &tail[1..];
                        break;
                    }
                    _ => break,
                }
                tail = &tail[1..];
            }
            rest = tail;
        }
        let path = if rest.is_empty() {
            if top { Vec::new() } else { prefix.to_vec() }
        } else {
            let base: &[u8] = if top { b"" } else { prefix };
            let resolved = repo_relative(base, BStr::new(rest))?;
            if resolved == b"." {
                Vec::new()
            } else {
                resolved
            }
        };
        items.push(PathspecItem {
            path,
            exclude,
            literal,
        });
    }
    Ok(Pathspec::new(items))
}

/// Git's `relative_path`: a path relative to the current directory, with
/// `./` naming that directory itself.
pub(crate) fn relative(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return path.to_vec();
    }
    let directory = path.ends_with(b"/");
    let body = path.strip_suffix(b"/").unwrap_or(path);
    let from: Vec<&[u8]> = prefix
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    let to: Vec<&[u8]> = body.split(|&byte| byte == b'/').collect();
    let shared = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut result = b"../".repeat(from.len() - shared);
    result.extend_from_slice(&to[shared..].join(&b'/'));
    if result.is_empty() {
        return b"./".to_vec();
    }
    if directory && !result.ends_with(b"/") {
        result.push(b'/');
    }
    result
}

const GREEN: &[u8] = b"\x1b[32m";
const RED: &[u8] = b"\x1b[31m";

struct Long<'a> {
    report: &'a StatusReport,
    context: &'a LongStatusContext,
    prefix: &'a [u8],
    hints: bool,
    color: bool,
    ahead_behind: bool,
    untracked: bool,
    show_stash: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Whence {
    Commit,
    Merge,
    CherryPick,
}

impl Long<'_> {
    fn hint(&self, out: &mut impl Write, text: &str) -> Result<()> {
        if self.hints {
            writeln!(out, "  ({text})")?;
        }
        Ok(())
    }

    fn paint(&self, out: &mut impl Write, color: &[u8], bytes: &[u8]) -> Result<()> {
        crate::terminal::paint(out, self.color.then_some(color), bytes)?;
        Ok(())
    }

    fn path(&self, path: &[u8]) -> Result<Vec<u8>> {
        let mut quoted = Vec::new();
        write_quoted_path(&mut quoted, &relative(self.prefix, path), false, false)?;
        Ok(quoted)
    }

    fn write(&self, out: &mut impl Write) -> Result<()> {
        let report = self.report;
        let context = self.context;
        let branch = report.branch.as_ref();
        let initial = branch.is_none_or(|branch| branch.id.is_none());
        let rebasing = matches!(context.operation, Some(Operation::Rebase(_)))
            || context.merge_rebase.is_some();
        match branch.and_then(|branch| branch.name.as_deref()) {
            Some(name) => {
                out.write_all(b"On branch ")?;
                out.write_all(name)?;
                out.write_all(b"\n")?;
            }
            None if rebasing => {
                let progress = match (&context.operation, &context.merge_rebase) {
                    (Some(Operation::Rebase(progress)), _) | (_, Some(progress)) => progress,
                    _ => unreachable!("rebasing implies rebase progress"),
                };
                let what: &[u8] = if progress.interactive {
                    b"interactive rebase in progress; onto "
                } else {
                    b"rebase in progress; onto "
                };
                self.paint(out, RED, what)?;
                self.paint(out, RED, &progress.onto)?;
                out.write_all(b"\n")?;
            }
            None => match &context.detached_from {
                Some(detached) => {
                    let what: &[u8] = if detached.at {
                        b"HEAD detached at "
                    } else {
                        b"HEAD detached from "
                    };
                    self.paint(out, RED, what)?;
                    self.paint(out, RED, &detached.label)?;
                    out.write_all(b"\n")?;
                }
                None => {
                    self.paint(out, RED, b"Not currently on any branch.")?;
                    out.write_all(b"\n")?;
                }
            },
        }
        if !initial && let Some(branch) = branch {
            self.tracking(out, branch)?;
        }
        let unmerged: Vec<&TrackedStatus> = report
            .tracked
            .iter()
            .filter(|tracked| tracked.stages.is_some())
            .collect();
        let dirty = report
            .tracked
            .iter()
            .any(|tracked| tracked.stages.is_none() && tracked.entry.worktree != b' ');
        self.state(out, !unmerged.is_empty(), dirty)?;
        if initial {
            out.write_all(b"\nNo commits yet\n\n")?;
        }
        let whence = match context.operation {
            Some(Operation::Merge) => Whence::Merge,
            Some(Operation::CherryPick(_)) => Whence::CherryPick,
            _ => Whence::Commit,
        };
        let unstage = match whence {
            Whence::Commit if initial => Some("use \"git rm --cached <file>...\" to unstage"),
            Whence::Commit => Some("use \"git restore --staged <file>...\" to unstage"),
            Whence::Merge | Whence::CherryPick => None,
        };
        let staged: Vec<&TrackedStatus> = report
            .tracked
            .iter()
            .filter(|tracked| tracked.stages.is_none() && tracked.entry.index != b' ')
            .collect();
        if !staged.is_empty() {
            out.write_all(b"Changes to be committed:\n")?;
            if let Some(hint) = unstage {
                self.hint(out, hint)?;
            }
            for tracked in &staged {
                let from = (tracked.entry.index == b'R')
                    .then(|| tracked.rename.as_ref().map(|rename| rename.from.as_slice()))
                    .flatten();
                self.entry(
                    out,
                    GREEN,
                    (change_label(tracked.entry.index), 12),
                    &tracked.entry.path,
                    from,
                    b"",
                )?;
            }
            out.write_all(b"\n")?;
        }
        if !unmerged.is_empty() {
            out.write_all(b"Unmerged paths:\n")?;
            if let Some(hint) = unstage {
                self.hint(out, hint)?;
            }
            let both_deleted = unmerged
                .iter()
                .any(|tracked| [tracked.entry.index, tracked.entry.worktree] == *b"DD");
            let delete_modify = unmerged.iter().any(|tracked| {
                matches!(
                    [tracked.entry.index, tracked.entry.worktree],
                    [b'D', b'U'] | [b'U', b'D']
                )
            });
            let not_deleted = unmerged.iter().any(|tracked| {
                !matches!(
                    [tracked.entry.index, tracked.entry.worktree],
                    [b'D', b'D'] | [b'D', b'U'] | [b'U', b'D']
                )
            });
            self.hint(
                out,
                match (both_deleted, delete_modify, not_deleted) {
                    (false, false, _) => "use \"git add <file>...\" to mark resolution",
                    (true, false, false) => "use \"git rm <file>...\" to mark resolution",
                    _ => "use \"git add/rm <file>...\" as appropriate to mark resolution",
                },
            )?;
            for tracked in &unmerged {
                let label: &[u8] = match [tracked.entry.index, tracked.entry.worktree] {
                    [b'D', b'D'] => b"both deleted:",
                    [b'A', b'U'] => b"added by us:",
                    [b'U', b'D'] => b"deleted by them:",
                    [b'U', b'A'] => b"added by them:",
                    [b'D', b'U'] => b"deleted by us:",
                    [b'A', b'A'] => b"both added:",
                    _ => b"both modified:",
                };
                self.entry(out, RED, (label, 17), &tracked.entry.path, None, b"")?;
            }
            out.write_all(b"\n")?;
        }
        let unstaged: Vec<&TrackedStatus> = report
            .tracked
            .iter()
            .filter(|tracked| tracked.stages.is_none() && tracked.entry.worktree != b' ')
            .collect();
        if !unstaged.is_empty() {
            out.write_all(b"Changes not staged for commit:\n")?;
            if unstaged
                .iter()
                .any(|tracked| tracked.entry.worktree == b'D')
            {
                self.hint(
                    out,
                    "use \"git add/rm <file>...\" to update what will be committed",
                )?;
            } else {
                self.hint(
                    out,
                    "use \"git add <file>...\" to update what will be committed",
                )?;
            }
            self.hint(
                out,
                "use \"git restore <file>...\" to discard changes in working directory",
            )?;
            if unstaged.iter().any(|tracked| {
                tracked
                    .submodule
                    .is_some_and(|flags| flags.modified || flags.untracked)
            }) {
                self.hint(
                    out,
                    "commit or discard the untracked or modified content in submodules",
                )?;
            }
            for tracked in &unstaged {
                let from = (tracked.entry.worktree == b'R')
                    .then(|| tracked.rename.as_ref().map(|rename| rename.from.as_slice()))
                    .flatten();
                // Git names what changed inside a checked-out submodule.
                let mut suffix = Vec::new();
                if let Some(flags) = tracked.submodule.filter(|_| tracked.entry.worktree == b'M') {
                    let parts: Vec<&str> = [
                        (flags.commit_changed, "new commits"),
                        (flags.modified, "modified content"),
                        (flags.untracked, "untracked content"),
                    ]
                    .into_iter()
                    .filter_map(|(set, text)| set.then_some(text))
                    .collect();
                    if !parts.is_empty() {
                        suffix = format!(" ({})", parts.join(", ")).into_bytes();
                    }
                }
                self.entry(
                    out,
                    RED,
                    (change_label(tracked.entry.worktree), 12),
                    &tracked.entry.path,
                    from,
                    &suffix,
                )?;
            }
            out.write_all(b"\n")?;
        }
        if self.untracked {
            for (title, hint, paths) in [
                (
                    "Untracked files:",
                    "use \"git add <file>...\" to include in what will be committed",
                    &report.untracked,
                ),
                (
                    "Ignored files:",
                    "use \"git add -f <file>...\" to include in what will be committed",
                    &report.ignored,
                ),
            ] {
                if paths.is_empty() {
                    continue;
                }
                writeln!(out, "{title}")?;
                self.hint(out, hint)?;
                for path in paths {
                    out.write_all(b"\t")?;
                    self.paint(out, RED, &self.path(path)?)?;
                    out.write_all(b"\n")?;
                }
                out.write_all(b"\n")?;
            }
        }
        // A merge with every selected conflict resolved can be concluded
        // even when nothing differs from HEAD.
        let committable = !staged.is_empty() || (whence == Whence::Merge && unmerged.is_empty());
        if !self.untracked && committable {
            out.write_all(b"Untracked files not listed")?;
            if self.hints {
                out.write_all(b" (use -u option to show untracked files)")?;
            }
            out.write_all(b"\n")?;
        }
        if !committable {
            let dirty = !unstaged.is_empty() || !unmerged.is_empty();
            let line: &[u8] = match (self.hints, dirty) {
                (true, true) => {
                    b"no changes added to commit (use \"git add\" and/or \"git commit -a\")"
                }
                (false, true) => b"no changes added to commit",
                _ if self.untracked && !report.untracked.is_empty() => {
                    if self.hints {
                        b"nothing added to commit but untracked files present (use \"git add\" to track)"
                    } else {
                        b"nothing added to commit but untracked files present"
                    }
                }
                _ if initial => {
                    if self.hints {
                        b"nothing to commit (create/copy files and use \"git add\" to track)"
                    } else {
                        b"nothing to commit"
                    }
                }
                _ if !self.untracked => {
                    if self.hints {
                        b"nothing to commit (use -u to show untracked files)"
                    } else {
                        b"nothing to commit"
                    }
                }
                _ => b"nothing to commit, working tree clean",
            };
            out.write_all(line)?;
            out.write_all(b"\n")?;
        }
        if self.show_stash && context.stash_entries > 0 {
            let count = context.stash_entries;
            writeln!(
                out,
                "Your stash currently has {count} {}",
                if count == 1 { "entry" } else { "entries" }
            )?;
        }
        Ok(())
    }

    fn entry(
        &self,
        out: &mut impl Write,
        color: &[u8],
        (label, width): (&[u8], usize),
        path: &[u8],
        from: Option<&[u8]>,
        suffix: &[u8],
    ) -> Result<()> {
        let mut line = label.to_vec();
        line.resize(width.max(label.len() + 1), b' ');
        if let Some(from) = from {
            line.extend_from_slice(&self.path(from)?);
            line.extend_from_slice(b" -> ");
        }
        line.extend_from_slice(&self.path(path)?);
        line.extend_from_slice(suffix);
        out.write_all(b"\t")?;
        self.paint(out, color, &line)?;
        out.write_all(b"\n")?;
        Ok(())
    }

    fn tracking(&self, out: &mut impl Write, branch: &BranchStatus) -> Result<()> {
        let Some(upstream) = &branch.upstream else {
            return Ok(());
        };
        let name = String::from_utf8_lossy(upstream);
        let plural = |count: usize| if count == 1 { "commit" } else { "commits" };
        match branch.ahead_behind {
            None => {
                writeln!(
                    out,
                    "Your branch is based on '{name}', but the upstream is gone."
                )?;
                self.hint(out, "use \"git branch --unset-upstream\" to fixup")?;
            }
            Some((0, 0)) => writeln!(out, "Your branch is up to date with '{name}'.")?,
            Some(_) if !self.ahead_behind => {
                writeln!(out, "Your branch and '{name}' refer to different commits.")?;
                self.hint(out, "use \"git status --ahead-behind\" for details")?;
            }
            Some((ahead, 0)) => {
                writeln!(
                    out,
                    "Your branch is ahead of '{name}' by {ahead} {}.",
                    plural(ahead)
                )?;
                self.hint(out, "use \"git push\" to publish your local commits")?;
            }
            Some((0, behind)) => {
                writeln!(
                    out,
                    "Your branch is behind '{name}' by {behind} {}, and can be fast-forwarded.",
                    plural(behind)
                )?;
                self.hint(out, "use \"git pull\" to update your local branch")?;
            }
            Some((ahead, behind)) => {
                writeln!(out, "Your branch and '{name}' have diverged,")?;
                writeln!(
                    out,
                    "and have {ahead} and {behind} different commits each, respectively."
                )?;
                self.hint(
                    out,
                    "use \"git pull\" if you want to integrate the remote branch with yours",
                )?;
            }
        }
        out.write_all(b"\n")?;
        Ok(())
    }

    fn state(&self, out: &mut impl Write, unmerged: bool, dirty: bool) -> Result<()> {
        let context = self.context;
        match &context.operation {
            Some(Operation::Merge) => {
                if let Some(progress) = &context.merge_rebase {
                    self.rebase_information(out, progress)?;
                    out.write_all(b"\n")?;
                }
                if unmerged {
                    out.write_all(b"You have unmerged paths.\n")?;
                    self.hint(out, "fix conflicts and run \"git commit\"")?;
                    self.hint(out, "use \"git merge --abort\" to abort the merge")?;
                } else {
                    out.write_all(b"All conflicts fixed but you are still merging.\n")?;
                    self.hint(out, "use \"git commit\" to conclude merge")?;
                }
                out.write_all(b"\n")?;
            }
            Some(Operation::Am { empty_patch }) => {
                out.write_all(b"You are in the middle of an am session.\n")?;
                if *empty_patch {
                    out.write_all(b"The current patch is empty.\n")?;
                } else {
                    self.hint(out, "fix conflicts and then run \"git am --continue\"")?;
                }
                self.hint(out, "use \"git am --skip\" to skip this patch")?;
                self.hint(out, "use \"git am --abort\" to restore the original branch")?;
                out.write_all(b"\n")?;
            }
            Some(Operation::Rebase(progress)) => {
                if progress.interactive {
                    self.rebase_information(out, progress)?;
                }
                let target = |what: &str, during: &str| match &progress.branch {
                    Some(branch) => format!(
                        "You are currently {what} branch '{}' on '{}'.",
                        String::from_utf8_lossy(branch),
                        String::from_utf8_lossy(&progress.onto)
                    ),
                    None => format!("You are currently {during}."),
                };
                if unmerged {
                    writeln!(out, "{}", target("rebasing", "rebasing"))?;
                    self.hint(out, "fix conflicts and then run \"git rebase --continue\"")?;
                    self.hint(out, "use \"git rebase --skip\" to skip this patch")?;
                    self.hint(
                        out,
                        "use \"git rebase --abort\" to check out the original branch",
                    )?;
                } else if !progress.interactive || !progress.editing {
                    writeln!(out, "{}", target("rebasing", "rebasing"))?;
                    self.hint(out, "all conflicts fixed: run \"git rebase --continue\"")?;
                } else if progress.splitting && dirty {
                    let line = match &progress.branch {
                        Some(branch) => format!(
                            "You are currently splitting a commit while rebasing branch '{}' on '{}'.",
                            String::from_utf8_lossy(branch),
                            String::from_utf8_lossy(&progress.onto)
                        ),
                        None => "You are currently splitting a commit during a rebase.".to_owned(),
                    };
                    writeln!(out, "{line}")?;
                    self.hint(
                        out,
                        "Once your working directory is clean, run \"git rebase --continue\"",
                    )?;
                } else {
                    let line = match &progress.branch {
                        Some(branch) => format!(
                            "You are currently editing a commit while rebasing branch '{}' on '{}'.",
                            String::from_utf8_lossy(branch),
                            String::from_utf8_lossy(&progress.onto)
                        ),
                        None => "You are currently editing a commit during a rebase.".to_owned(),
                    };
                    writeln!(out, "{line}")?;
                    self.hint(
                        out,
                        "use \"git commit --amend\" to amend the current commit",
                    )?;
                    self.hint(
                        out,
                        "use \"git rebase --continue\" once you are satisfied with your changes",
                    )?;
                }
                out.write_all(b"\n")?;
            }
            Some(Operation::CherryPick(commit)) => {
                self.sequencer(out, "cherry-pick", "cherry-picking", commit, unmerged)?;
            }
            Some(Operation::Revert(commit)) => {
                self.sequencer(out, "revert", "reverting", commit, unmerged)?;
            }
            None => {}
        }
        if let Some(branch) = &context.bisect {
            match branch {
                Some(branch) => writeln!(
                    out,
                    "You are currently bisecting, started from branch '{}'.",
                    String::from_utf8_lossy(branch)
                )?,
                None => out.write_all(b"You are currently bisecting.\n")?,
            }
            self.hint(
                out,
                "use \"git bisect reset\" to get back to the original branch",
            )?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }

    fn sequencer(
        &self,
        out: &mut impl Write,
        command: &str,
        doing: &str,
        commit: &Option<Vec<u8>>,
        unmerged: bool,
    ) -> Result<()> {
        let noun = if command == "revert" {
            "revert"
        } else {
            "cherry-pick"
        };
        match commit {
            Some(commit) => writeln!(
                out,
                "You are currently {doing} commit {}.",
                String::from_utf8_lossy(commit)
            )?,
            None if command == "revert" => out.write_all(b"Revert currently in progress.\n")?,
            None => out.write_all(b"Cherry-pick currently in progress.\n")?,
        }
        if unmerged {
            self.hint(
                out,
                &format!("fix conflicts and run \"git {command} --continue\""),
            )?;
        } else if commit.is_none() {
            self.hint(
                out,
                &format!("run \"git {command} --continue\" to continue"),
            )?;
        } else {
            self.hint(
                out,
                &format!("all conflicts fixed: run \"git {command} --continue\""),
            )?;
        }
        self.hint(
            out,
            &format!("use \"git {command} --skip\" to skip this patch"),
        )?;
        self.hint(
            out,
            &format!("use \"git {command} --abort\" to cancel the {noun} operation"),
        )?;
        out.write_all(b"\n")?;
        Ok(())
    }

    fn rebase_information(&self, out: &mut impl Write, progress: &RebaseProgress) -> Result<()> {
        let done = &progress.done;
        if done.is_empty() {
            out.write_all(b"No commands done.\n")?;
        } else {
            let count = done.len();
            if count == 1 {
                out.write_all(b"Last command done (1 command done):\n")?;
            } else {
                writeln!(out, "Last commands done ({count} commands done):")?;
            }
            for line in &done[count.saturating_sub(2)..] {
                out.write_all(b"   ")?;
                out.write_all(line)?;
                out.write_all(b"\n")?;
            }
            if count > 2 {
                out.write_all(b"  (see more in file ")?;
                out.write_all(&progress.done_path)?;
                out.write_all(b")\n")?;
            }
        }
        let todo = &progress.todo;
        if todo.is_empty() {
            out.write_all(b"No commands remaining.\n")?;
        } else {
            let count = todo.len();
            if count == 1 {
                out.write_all(b"Next command to do (1 remaining command):\n")?;
            } else {
                writeln!(out, "Next commands to do ({count} remaining commands):")?;
            }
            for line in todo.iter().take(2) {
                out.write_all(b"   ")?;
                out.write_all(line)?;
                out.write_all(b"\n")?;
            }
            self.hint(out, "use \"git rebase --edit-todo\" to view and edit")?;
        }
        Ok(())
    }
}

fn change_label(code: u8) -> &'static [u8] {
    match code {
        b'A' => b"new file:",
        b'C' => b"copied:",
        b'D' => b"deleted:",
        b'R' => b"renamed:",
        b'T' => b"typechange:",
        b'U' => b"unmerged:",
        b'M' => b"modified:",
        _ => b"unknown:",
    }
}

#[cfg(test)]
mod tests {
    use super::relative;

    #[test]
    fn relative_paths_match_git() {
        assert_eq!(relative(b"", b"a/b"), b"a/b");
        assert_eq!(relative(b"d", b"d/"), b"./");
        assert_eq!(relative(b"d", b"d/a"), b"a");
        assert_eq!(relative(b"d", b"top"), b"../top");
        assert_eq!(relative(b"d", b"d/e/"), b"e/");
        assert_eq!(relative(b"d/e", b"x/"), b"../../x/");
    }
}
