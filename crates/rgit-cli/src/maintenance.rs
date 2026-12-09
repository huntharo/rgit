use std::{io::Write, path::Path};

use clap::{Args, Subcommand};
use rgit_core::{
    Repository,
    maintenance::{CleanMode, CleanOptions, FsckOptions, RepackOptions},
};

use crate::{Command, Result, worktree_prefix, write_entry_path};

#[derive(Args)]
pub(crate) struct Repack {
    #[arg(short)]
    all: bool,
    #[arg(short)]
    delete: bool,
    #[arg(long)]
    write_midx: bool,
    #[arg(short = 'b', long = "write-bitmap-index")]
    write_bitmap: bool,
}

#[derive(Subcommand)]
pub(crate) enum CommitGraph {
    Write {
        #[arg(long, required = true)]
        reachable: bool,
    },
    Verify,
}

#[derive(Args)]
pub(crate) struct Fsck {
    #[arg(long)]
    strict: bool,
    #[arg(long)]
    full: bool,
    #[arg(long)]
    connectivity_only: bool,
}

#[derive(Args)]
pub(crate) struct Clean {
    #[arg(short = 'n', long, required_unless_present = "force")]
    dry_run: bool,
    #[arg(short, long)]
    force: bool,
    #[arg(short = 'd')]
    directories: bool,
    #[arg(short = 'x', conflicts_with = "only_ignored")]
    include_ignored: bool,
    #[arg(short = 'X')]
    only_ignored: bool,
}

pub(crate) fn supported(command: &Command) -> bool {
    matches!(
        command,
        Command::Repack(_)
            | Command::Gc
            | Command::CommitGraph { .. }
            | Command::Fsck(_)
            | Command::Clean(_)
            | Command::MergeBase { .. }
            | Command::RevList { .. }
    )
}

pub(crate) fn run(
    command: &Command,
    repo: &Repository,
    directory: &Path,
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let code = match command {
        Command::Repack(args) => {
            repo.repack(RepackOptions {
                all: args.all,
                delete: args.delete,
                write_midx: args.write_midx,
                write_bitmap: args.write_bitmap,
            })?;
            0
        }
        Command::Gc => {
            repo.gc()?;
            0
        }
        Command::CommitGraph {
            action: CommitGraph::Write { .. },
        } => {
            repo.write_commit_graph()?;
            0
        }
        Command::CommitGraph {
            action: CommitGraph::Verify,
        } => match repo.verify_commit_graph() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        },
        Command::Fsck(args) => {
            let report = repo.fsck(FsckOptions {
                strict: args.strict,
                connectivity_only: args.connectivity_only,
            })?;
            for error in report.errors {
                eprintln!("error: {error}");
            }
            for (kind, id) in report.missing {
                writeln!(
                    out,
                    "missing {} {id}",
                    kind.map_or("unknown", |kind| kind.as_str())
                )?;
            }
            for (kind, id) in report.dangling {
                writeln!(out, "dangling {kind} {id}")?;
            }
            report.status
        }
        Command::Clean(args) => {
            let prefix = worktree_prefix(repo, directory)?;
            let mode = if args.dry_run {
                CleanMode::DryRun
            } else {
                CleanMode::Remove
            };
            let paths = repo.clean(
                &prefix,
                CleanOptions {
                    mode,
                    directories: args.directories,
                    include_ignored: args.include_ignored,
                    only_ignored: args.only_ignored,
                },
            )?;
            for path in paths {
                out.write_all(if args.dry_run {
                    b"Would remove "
                } else {
                    b"Removing "
                })?;
                let relative = if prefix.is_empty() {
                    &path
                } else {
                    &path[prefix.len() + 1..]
                };
                write_entry_path(out, relative, false, false)?;
            }
            0
        }
        _ => return Ok(None),
    };
    out.flush()?;
    Ok(Some(code))
}
