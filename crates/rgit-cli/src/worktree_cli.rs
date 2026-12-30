//! Linked worktree commands and their output.

use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    BStr,
    write::{LocalRepository, Worktree, WorktreeTarget},
};

use crate::{Result, history_cli, os_bytes, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum WorktreeRoot {
    /// Manage linked worktrees.
    #[command(
        before_help = "usage: git worktree add [--[no-]reflink] <path> [<commit-ish>]\n   or: git worktree reflink [-n] [--porcelain [-z]]"
    )]
    Worktree(Box<WorktreeArgs>),
}

impl WorktreeRoot {
    pub(crate) fn is_add(&self) -> bool {
        let Self::Worktree(args) = self;
        matches!(args.command, WorktreeCommand::Add(_))
    }
}

#[derive(Args)]
pub(crate) struct WorktreeArgs {
    #[command(subcommand)]
    command: WorktreeCommand,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum WorktreeCommand {
    /// Create a linked worktree, trying copy-on-write on eligible filesystems.
    Add(Box<WorktreeAddArgs>),
    /// List the main and linked worktrees.
    List(Box<WorktreeListArgs>),
    /// Remove a linked worktree.
    Remove(Box<WorktreeRemoveArgs>),
    /// Prevent a linked worktree from being pruned or moved.
    Lock(Box<WorktreeLockArgs>),
    /// Remove the administrative lock from a linked worktree.
    Unlock(Box<WorktreePathArgs>),
    /// Remove stale registrations.
    Prune(Box<WorktreePruneArgs>),
    /// Move a linked worktree to another directory.
    Move(Box<WorktreeMoveArgs>),
    /// Recover worktree links after a manual move.
    Repair(Box<WorktreeRepairArgs>),
    /// Replace duplicate clean tracked files across worktrees with verified
    /// copy-on-write clones of one canonical copy.
    Reshare(Box<WorktreeReshareArgs>),
    /// Share clean files in this checkout with other worktrees.
    Reflink {
        #[arg(short = 'n', long)]
        dry_run: bool,
        #[arg(long)]
        porcelain: bool,
        #[arg(short = 'z', requires = "porcelain")]
        nul: bool,
    },
}

#[derive(Args)]
struct WorktreeAddArgs {
    #[arg(short, long)]
    quiet: bool,
    #[arg(long, overrides_with = "no_reflink")]
    reflink: bool,
    #[arg(long,overrides_with="reflink",conflicts_with_all=["cow","reflink_source"])]
    no_reflink: bool,
    #[arg(short = 'b', conflicts_with = "detach")]
    branch: Option<OsString>,
    #[arg(long)]
    detach: bool,
    /// Create the worktree on a new unborn branch with an empty index.
    #[arg(long, conflicts_with = "detach")]
    orphan: bool,
    /// Keep the new worktree locked after creation.
    #[arg(long)]
    lock: bool,
    /// The lock reason (requires --lock).
    #[arg(long, requires = "lock")]
    reason: Option<OsString>,
    /// Try copy-on-write when supported (also the default).
    #[arg(long)]
    cow: bool,
    /// Pin a source worktree by path or administrative name.
    #[arg(long)]
    reflink_source: Option<PathBuf>,
    path: PathBuf,
    start: Option<OsString>,
}

#[derive(Args)]
struct WorktreeListArgs {
    #[arg(short, long, conflicts_with = "porcelain")]
    verbose: bool,
    #[arg(long)]
    porcelain: bool,
    #[arg(short = 'z', requires = "porcelain")]
    nul: bool,
}

#[derive(Args)]
struct WorktreeRemoveArgs {
    #[arg(short = 'f', long, action = clap::ArgAction::Count)]
    force: u8,
    path: PathBuf,
}

#[derive(Args)]
struct WorktreeLockArgs {
    #[arg(long)]
    reason: Option<OsString>,
    path: PathBuf,
}

#[derive(Args)]
struct WorktreePathArgs {
    path: PathBuf,
}

#[derive(Args)]
struct WorktreePruneArgs {
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(short, long)]
    verbose: bool,
    #[arg(long)]
    expire: Option<String>,
}

#[derive(Args)]
struct WorktreeMoveArgs {
    #[arg(short, long, action = clap::ArgAction::Count)]
    force: u8,
    path: PathBuf,
    destination: PathBuf,
}

#[derive(Args)]
struct WorktreeRepairArgs {
    paths: Vec<PathBuf>,
}

#[derive(Args)]
struct WorktreeReshareArgs {
    /// Report candidate files and bytes without changing anything.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// List each file, skip and recovery.
    #[arg(short, long)]
    verbose: bool,
}

pub(crate) fn run(command: &WorktreeRoot, directory: &Path, out: &mut impl Write) -> Result<u8> {
    fn bytes(value: &Option<OsString>) -> Result<Option<&BStr>> {
        value.as_deref().map(os_bytes).transpose()
    }

    let WorktreeRoot::Worktree(args) = command;
    let repo = LocalRepository::discover_tags(directory)?;
    match &args.command {
        WorktreeCommand::Add(args) => {
            let start = bytes(&args.start)?.map(AsRef::as_ref);
            let leaf;
            let request = if args.orphan {
                if start.is_some() {
                    return Err("option '--orphan' and commit-ish cannot be used together".into());
                }
                match bytes(&args.branch)? {
                    Some(branch) => WorktreeTarget::Orphan(branch.as_ref()),
                    None => {
                        leaf = args
                            .path
                            .file_name()
                            .map(|name| os_bytes(name).map(|b| AsRef::<[u8]>::as_ref(b).to_vec()))
                            .transpose()?
                            .ok_or("worktree path has no final component")?;
                        WorktreeTarget::Orphan(&leaf)
                    }
                }
            } else if let Some(branch) = bytes(&args.branch)? {
                WorktreeTarget::New { branch, start }
            } else if args.detach {
                WorktreeTarget::Detached(start)
            } else {
                WorktreeTarget::Auto(start)
            };
            let reason = bytes(&args.reason)?.map_or(&[][..], AsRef::as_ref);
            let source = args
                .reflink_source
                .as_deref()
                .map(|path| worktree_selector(directory, path));
            repo.add_worktree_reflink(
                &directory.join(&args.path),
                request,
                args.lock.then_some(reason),
                source.as_deref(),
                if args.no_reflink {
                    Some(false)
                } else if args.reflink {
                    Some(true)
                } else {
                    None
                },
            )?;
        }
        WorktreeCommand::List(args) => {
            let null_head = rgit_core::ObjectId::null(repo.hash()).to_string();
            let entries = repo.worktrees()?;
            let paths = entries
                .iter()
                .map(|entry| crate::git_path_bytes(dunce::simplified(&entry.path)))
                .collect::<Result<Vec<_>>>()?;
            let width = paths.iter().map(|path| path.len()).max().unwrap_or(0);
            let (abbreviated, oid_width) = if args.porcelain {
                (Vec::new(), 0)
            } else {
                repo.abbreviate_worktree_heads(&entries)?
            };
            for (index, (entry, path)) in entries.iter().zip(paths).enumerate() {
                let short_id = abbreviated.get(index).and_then(Option::as_deref);
                print_worktree(
                    out,
                    entry,
                    args,
                    &path,
                    width,
                    null_head.as_bytes(),
                    short_id,
                    oid_width,
                )?;
            }
        }
        WorktreeCommand::Remove(args) => {
            repo.remove_worktree_with_force(&directory.join(&args.path), args.force)?;
        }
        WorktreeCommand::Lock(args) => {
            repo.lock_worktree(
                &worktree_selector(directory, &args.path),
                bytes(&args.reason)?.map_or(&[], AsRef::as_ref),
            )?;
        }
        WorktreeCommand::Unlock(args) => {
            repo.unlock_worktree(&worktree_selector(directory, &args.path))?;
        }
        WorktreeCommand::Move(args) => {
            repo.move_worktree(
                &worktree_selector(directory, &args.path),
                &directory.join(&args.destination),
                args.force,
            )?;
        }
        WorktreeCommand::Repair(args) => {
            let paths = args
                .paths
                .iter()
                .map(|path| directory.join(path))
                .collect::<Vec<_>>();
            repo.repair_worktrees(&paths)?;
        }
        WorktreeCommand::Reflink {
            dry_run,
            porcelain,
            nul,
        } => {
            let report = repo.reflink_worktree(*dry_run)?;
            if *porcelain {
                print_reflink(out, &report, *nul)?;
            } else {
                print_reshare(out, &report, false)?;
            }
        }
        WorktreeCommand::Reshare(args) => {
            print_reshare(out, &repo.reshare_worktrees(args.dry_run)?, args.verbose)?;
        }
        WorktreeCommand::Prune(args) => {
            let cutoff = args.expire.as_deref().map(worktree_cutoff).transpose()?;
            // Like C Git, prune reports removals on standard error.
            let mut err = crate::runner::Stderr;
            for item in repo.prune_worktrees(cutoff, args.dry_run)? {
                if args.verbose || args.dry_run {
                    err.write_all(b"Removing worktrees/")?;
                    err.write_all(&item.name)?;
                    writeln!(err, ": {}", item.reason)?;
                }
            }
        }
    }
    out.flush()?;
    Ok(0)
}

fn print_reflink(
    out: &mut impl Write,
    r: &rgit_core::write::ReshareReport,
    nul: bool,
) -> Result<()> {
    use std::collections::BTreeMap;
    let sep = if nul { '\0' } else { '\n' };
    write!(
        out,
        "reflink 1{sep}backend clone-replace{sep}dry-run {}{sep}{sep}",
        u8::from(r.dry_run)
    )?;
    let mut outcomes = BTreeMap::new();
    for skip in &r.skipped {
        let reason = match skip.reason {
            "index-entry" | "target-unavailable" => skip.reason,
            "modified" => "target-dirty",
            "hard-linked" => "hardlinked-target",
            "changed during reshare" => "target-changed",
            _ => "special-metadata",
        };
        outcomes.insert(&skip.path, ("skipped", reason));
    }
    for path in &r.already {
        outcomes.insert(path, ("already-shared", "fully-shared"));
    }
    for item in &r.shared {
        outcomes.insert(
            &item.path,
            (
                if r.dry_run { "eligible" } else { "reshared" },
                "fully-shared",
            ),
        );
    }
    let mut skipped = 0;
    for path in &r.entries {
        let (status, reason) = outcomes
            .get(path)
            .copied()
            .unwrap_or(("skipped", "no-donor"));
        if status == "skipped" {
            skipped += 1;
        }
        out.write_all(b"path ")?;
        let name = crate::git_path_bytes(path.strip_prefix(&r.root)?)?;
        if nul {
            out.write_all(&name)?;
        } else {
            write_entry_path(out, &name, false, false)?;
        }
        write!(out, "{sep}status {status}{sep}reason {reason}{sep}{sep}")?;
    }
    let eligible = r.shared.len();
    let reshared = if r.dry_run { 0 } else { eligible };
    let reduction = if r.unknown != 0 && r.unknown == eligible {
        "unknown".to_owned()
    } else {
        r.reduction.to_string()
    };
    let observed = if r.dry_run { "0" } else { &reduction };
    write!(
        out,
        "summary{sep}scanned {}{sep}reshared {reshared}{sep}already-shared {}{sep}skipped {skipped}{sep}failed 0{sep}eligible {eligible}{sep}observed-private-reduction {observed}{sep}potential-private-reduction {reduction}{sep}allocation-unknown {}{sep}{sep}",
        r.entries.len(),
        r.already.len(),
        r.unknown
    )?;
    Ok(())
}

fn print_reshare(
    out: &mut impl Write,
    report: &rgit_core::write::ReshareReport,
    verbose: bool,
) -> Result<()> {
    let path =
        |path: &Path| os_bytes(path.as_os_str()).map(|bytes| AsRef::<[u8]>::as_ref(bytes).to_vec());
    let (shared, recovered) = if report.dry_run {
        ("would reshare", "would recover")
    } else {
        ("reshared", "recovered")
    };
    if verbose {
        for item in &report.shared {
            out.write_all(shared.as_bytes())?;
            out.write_all(b" ")?;
            out.write_all(&path(&item.path)?)?;
            out.write_all(b" from ")?;
            out.write_all(&path(&item.donor)?)?;
            writeln!(out, " ({} bytes)", item.bytes)?;
        }
        for skip in &report.skipped {
            out.write_all(b"skipped ")?;
            out.write_all(&path(&skip.path)?)?;
            writeln!(out, ": {}", skip.reason)?;
        }
        for item in &report.recovered {
            out.write_all(recovered.as_bytes())?;
            out.write_all(b" ")?;
            out.write_all(&path(item)?)?;
            writeln!(out)?;
        }
    }
    for item in &report.retained {
        out.write_all(b"retained ")?;
        out.write_all(&path(item)?)?;
        writeln!(
            out,
            " (may hold changes made during an interrupted reshare)"
        )?;
    }
    let count = report.shared.len();
    writeln!(
        out,
        "{shared} {count} file{}, {} bytes",
        if count == 1 { "" } else { "s" },
        report.bytes()
    )?;
    Ok(())
}

fn worktree_selector(directory: &Path, path: &Path) -> PathBuf {
    let joined = directory.join(path);
    if !path.is_absolute()
        && matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        )
        && !joined.exists()
    {
        path.to_path_buf()
    } else {
        joined
    }
}

fn worktree_cutoff(value: &str) -> Result<i64> {
    let now = || -> Result<i64> {
        Ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            .try_into()?)
    };
    match value {
        "never" => return Ok(i64::MIN),
        "all" => return Ok(i64::MAX),
        "now" => return now(),
        _ => {}
    }
    let relative = value
        .split(|c: char| c == '.' || c.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if let [count, unit, "ago"] = relative.as_slice() {
        let count = count.parse::<i64>()?;
        let unit = match unit.trim_end_matches('s') {
            "second" => 1,
            "minute" => 60,
            "hour" => 3600,
            "day" => 86400,
            "week" => 604800,
            _ => return Err("unsupported worktree expiry unit".into()),
        };
        return Ok(now()?.saturating_sub(count.saturating_mul(unit)));
    }
    history_cli::history_date(value)
}

#[allow(clippy::too_many_arguments)]
fn print_worktree(
    out: &mut impl Write,
    entry: &Worktree,
    args: &WorktreeListArgs,
    path: &[u8],
    width: usize,
    null_head: &[u8],
    short_id: Option<&str>,
    oid_width: usize,
) -> Result<()> {
    let nul = args.nul;
    let id = entry
        .id
        .map(|id| id.to_hex())
        .transpose()
        .map_err(rgit_core::Error::from)?;
    if args.porcelain {
        let sep = if nul { 0 } else { b'\n' };
        out.write_all(b"worktree ")?;
        if nul {
            out.write_all(path)?;
            out.write_all(&[sep])?;
        } else {
            write_entry_path(out, path, false, false)?;
        }
        if entry.bare {
            out.write_all(b"bare")?;
        } else {
            out.write_all(b"HEAD ")?;
            out.write_all(id.as_deref().unwrap_or(null_head))?;
            out.write_all(&[sep])?;
            if let Some(branch) = &entry.branch {
                out.write_all(b"branch ")?;
                out.write_all(branch)?;
            } else {
                out.write_all(b"detached")?;
            }
        }
        out.write_all(&[sep])?;
        if let Some(reason) = &entry.locked {
            out.write_all(b"locked")?;
            if !reason.is_empty() {
                out.write_all(b" ")?;
                if !nul {
                    write_entry_path(out, reason, false, false)?;
                } else {
                    out.write_all(reason)?;
                    out.write_all(&[sep])?;
                }
            } else {
                out.write_all(&[sep])?;
            }
        }
        if entry.prunable {
            out.write_all(b"prunable gitdir file points to non-existent location")?;
            out.write_all(&[sep])?;
        }
        out.write_all(&[sep])?;
    } else {
        out.write_all(path)?;
        write!(out, "{:padding$}", "", padding = width - path.len() + 1)?;
        if entry.bare {
            out.write_all(b"(bare)")?;
        } else {
            let short = short_id.unwrap_or("0000000");
            out.write_all(short.as_bytes())?;
            let pad = oid_width.saturating_sub(short.len());
            if pad > 0 {
                write!(out, "{:pad$}", "")?;
            }
            if let Some(branch) = &entry.branch {
                out.write_all(b" [")?;
                out.write_all(branch.strip_prefix(b"refs/heads/").unwrap_or(branch))?;
                out.write_all(b"]")?;
            } else {
                out.write_all(b" (detached HEAD)")?;
            }
        }
        if let Some(reason) = &entry.locked {
            if args.verbose && !reason.is_empty() {
                out.write_all(b"\n\tlocked: ")?;
                out.write_all(reason)?;
            } else {
                out.write_all(b" locked")?;
            }
        }
        if entry.prunable {
            if args.verbose {
                out.write_all(b"\n\tprunable: gitdir file points to non-existent location")?;
            } else {
                out.write_all(b" prunable")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}
