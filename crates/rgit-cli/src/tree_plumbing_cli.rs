//! Arguments and byte-oriented output for tree/index plumbing.

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::Path;

use clap::Args;
use rgit_core::diff_plumbing::{RawDiff, TreeDiff, TreeDiffInput, TreeDiffOptions};
use rgit_core::range_diff::RangeCommit;
use rgit_core::write::{IndexEdit, MergeTree, ReadTreeMode, UpdateIndexOptions};
use rgit_core::{ObjectId, Repository};

use crate::{Command, Result, investigation, os_bytes, write_entry_path};

#[derive(Args)]
pub struct MergeTreeArgs {
    #[arg(long, required = true)]
    write_tree: bool,
    #[arg(long)]
    merge_base: Option<OsString>,
    #[arg(long)]
    name_only: bool,
    #[arg(long, conflicts_with = "no_messages")]
    messages: bool,
    #[arg(long)]
    no_messages: bool,
    #[arg(short = 'z')]
    nul: bool,
    left: OsString,
    right: OsString,
}

#[derive(Args)]
pub struct RangeDiffArgs {
    #[arg(required = true, num_args = 1..=3)]
    ranges: Vec<OsString>,
}

#[derive(Args)]
pub struct WriteTreeArgs {
    #[arg(long)]
    missing_ok: bool,
    #[arg(long)]
    prefix: Option<OsString>,
}

#[derive(Args)]
pub struct ReadTreeArgs {
    #[arg(long, conflicts_with_all = ["reset", "merge", "prefix", "update"])]
    empty: bool,
    #[arg(long, conflicts_with_all = ["merge", "prefix"])]
    reset: bool,
    #[arg(short = 'm', conflicts_with = "prefix")]
    merge: bool,
    #[arg(short = 'u')]
    update: bool,
    #[arg(long)]
    prefix: Option<OsString>,
    #[arg(num_args = 0..=3)]
    revisions: Vec<OsString>,
}

#[derive(Args)]
pub struct UpdateIndexArgs {
    #[arg(long)]
    add: bool,
    #[arg(long)]
    remove: bool,
    #[arg(long, conflicts_with_all = ["chmod", "skip_worktree", "no_skip_worktree", "assume_unchanged", "no_assume_unchanged"])]
    force_remove: bool,
    #[arg(long)]
    cacheinfo: Vec<OsString>,
    #[arg(long, value_parser = ["+x", "-x"], allow_hyphen_values = true)]
    chmod: Option<String>,
    #[arg(long, conflicts_with = "no_skip_worktree")]
    skip_worktree: bool,
    #[arg(long)]
    no_skip_worktree: bool,
    #[arg(long, conflicts_with = "no_assume_unchanged")]
    assume_unchanged: bool,
    #[arg(long)]
    no_assume_unchanged: bool,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct DiffTreeArgs {
    #[command(flatten)]
    output: DiffOutput,
    #[arg(short = 'r')]
    recursive: bool,
    #[arg(long)]
    root: bool,
    #[arg(long)]
    no_commit_id: bool,
    #[arg(short = 'M', long = "find-renames", num_args = 0..=1, require_equals = true, default_missing_value = "50%", value_parser = similarity)]
    rename: Option<u8>,
    #[arg(long)]
    stdin: bool,
    #[arg(num_args = 0..=2, required_unless_present = "stdin")]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct DiffIndexArgs {
    #[command(flatten)]
    output: DiffOutput,
    #[command(flatten)]
    status: DiffStatus,
    #[arg(long)]
    cached: bool,
    revision: OsString,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct DiffFilesArgs {
    #[command(flatten)]
    output: DiffOutput,
    #[command(flatten)]
    status: DiffStatus,
    paths: Vec<OsString>,
}

#[derive(Args)]
struct DiffOutput {
    #[arg(long, conflicts_with = "name_status")]
    name_only: bool,
    #[arg(long)]
    name_status: bool,
    #[arg(short = 'z')]
    nul: bool,
}

#[derive(Args)]
struct DiffStatus {
    #[arg(long)]
    exit_code: bool,
    #[arg(long)]
    quiet: bool,
}

#[derive(Args)]
pub struct CheckRefFormatArgs {
    #[arg(long, conflicts_with = "branch")]
    allow_onelevel: bool,
    #[arg(long, conflicts_with = "branch")]
    refspec_pattern: bool,
    #[arg(long, conflicts_with = "branch")]
    normalize: bool,
    #[arg(long)]
    branch: bool,
    #[arg(allow_hyphen_values = true)]
    name: OsString,
}

pub fn run(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    let repo = || Repository::discover_scripting(directory);
    let status = match command {
        Command::MergeTree(args) => {
            let result = repo()?.merge_tree(
                os_bytes(&args.left)?,
                os_bytes(&args.right)?,
                args.merge_base.as_deref().map(os_bytes).transpose()?,
            )?;
            merge_tree_output(args, &result, out)?
        }
        Command::RangeDiff(args) => {
            let pairs = repo()?.range_diff(&bytes(&args.ranges)?)?;
            let width = pairs
                .iter()
                .flat_map(|pair| [pair.left.as_ref(), pair.right.as_ref()])
                .flatten()
                .map(|commit| commit.index)
                .max()
                .unwrap_or(1)
                .ilog10() as usize
                + 1;
            let abbreviation = pairs
                .iter()
                .flat_map(|pair| [pair.left.as_ref(), pair.right.as_ref()])
                .flatten()
                .map(|commit| commit.abbreviation.len())
                .max()
                .unwrap_or(7);
            for pair in pairs {
                range_label(out, pair.left.as_ref(), width, abbreviation)?;
                write!(out, " {} ", char::from(pair.status))?;
                range_label(out, pair.right.as_ref(), width, abbreviation)?;
                out.write_all(b" ")?;
                if let Some(commit) = pair.left.or(pair.right) {
                    out.write_all(&commit.subject)?;
                }
                out.write_all(b"\n")?;
                out.write_all(&pair.diff)?;
            }
            0
        }
        Command::WriteTree(args) => {
            let prefix = args.prefix.as_deref().map(os_bytes).transpose()?;
            writeln!(
                out,
                "{}",
                repo()?.write_tree(args.missing_ok, prefix.map(AsRef::as_ref))?
            )?;
            0
        }
        Command::ReadTree(args) => {
            let mode = if args.empty {
                ReadTreeMode::Empty
            } else if let Some(prefix) = &args.prefix {
                ReadTreeMode::Prefix(os_bytes(prefix)?.as_ref())
            } else if args.reset {
                ReadTreeMode::Reset
            } else if args.merge {
                ReadTreeMode::Merge
            } else if args.revisions.is_empty() && !args.update {
                ReadTreeMode::Empty
            } else {
                ReadTreeMode::Replace
            };
            repo()?.read_tree(mode, &bytes(&args.revisions)?, args.update)?;
            0
        }
        Command::UpdateIndex(args) => {
            update_index(&repo()?, directory, args)?;
            0
        }
        Command::DiffTree(args) => {
            diff_tree(&repo()?, directory, args, out)?;
            0
        }
        Command::DiffIndex(args) => {
            let repo = repo()?;
            let rows = repo.diff_index(
                os_bytes(&args.revision)?,
                &investigation::paths(&repo, directory, &args.paths)?,
                args.cached,
            )?;
            diff_status(&repo, &rows, &args.output, &args.status, out)?
        }
        Command::DiffFiles(args) => {
            let repo = repo()?;
            let rows = repo.diff_files(&investigation::paths(&repo, directory, &args.paths)?)?;
            diff_status(&repo, &rows, &args.output, &args.status, out)?
        }
        Command::CheckRefFormat(args) => check_ref(directory, args, out)?,
        _ => return Ok(None),
    };
    Ok(Some(status))
}

fn bytes(args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    args.iter().map(|arg| Ok(os_bytes(arg)?.to_vec())).collect()
}

fn merge_tree_output(args: &MergeTreeArgs, result: &MergeTree, out: &mut impl Write) -> Result<u8> {
    let term = terminator(args.nul);
    let conflicts = !result.conflicts.is_empty();
    write!(out, "{}", result.id)?;
    out.write_all(term)?;
    for (path, stages) in &result.conflicts {
        if args.name_only {
            write_entry_path(out, path, args.nul, false)?;
        } else {
            for (index, entry) in [(1, stages.base), (2, stages.ours), (3, stages.theirs)] {
                if let Some(entry) = entry {
                    write!(
                        out,
                        "{:06o} {} {index}\t",
                        entry.mode,
                        ObjectId::from(entry.oid)
                    )?;
                    write_entry_path(out, path, args.nul, false)?;
                }
            }
        }
    }
    if args.messages || (conflicts && !args.no_messages) {
        out.write_all(term)?;
        for message in &result.messages {
            if args.nul {
                write!(out, "{}", message.paths.len())?;
                out.write_all(term)?;
                for path in &message.paths {
                    out.write_all(path)?;
                    out.write_all(term)?;
                }
                out.write_all(message.kind.as_bytes())?;
                out.write_all(term)?;
            }
            out.write_all(&message.text)?;
            if args.nul {
                out.write_all(term)?;
            }
        }
    }
    Ok(u8::from(conflicts))
}

fn range_label(
    out: &mut impl Write,
    commit: Option<&RangeCommit>,
    width: usize,
    abbreviation: usize,
) -> Result<()> {
    if let Some(commit) = commit {
        write!(
            out,
            "{:>width$}:  {:>abbreviation$}",
            commit.index, commit.abbreviation
        )?;
    } else {
        write!(out, "{:>width$}:  {}", "-", "-".repeat(abbreviation))?;
    }
    Ok(())
}

fn update_index(repo: &Repository, directory: &Path, args: &UpdateIndexArgs) -> Result<()> {
    let paths = investigation::paths(repo, directory, &args.paths)?;
    let cache = bytes(&args.cacheinfo)?;
    let mut edits = Vec::new();
    for descriptor in &cache {
        let mut fields = descriptor.splitn(3, |&byte| byte == b',');
        let invalid = || "cacheinfo requires mode,object,path";
        let mode = fields.next().ok_or_else(invalid)?;
        let mode = u32::from_str_radix(std::str::from_utf8(mode)?, 8)?;
        let id = ObjectId::from_hex(fields.next().ok_or_else(invalid)?)?;
        let path = fields.next().ok_or_else(invalid)?;
        edits.push(IndexEdit::Cache { path, mode, id });
    }
    let skip_worktree = flag(args.skip_worktree, args.no_skip_worktree);
    let assume_unchanged = flag(args.assume_unchanged, args.no_assume_unchanged);
    for path in &paths {
        if args.force_remove {
            edits.push(IndexEdit::Remove(path));
        } else {
            if (skip_worktree.is_none() && assume_unchanged.is_none()) || args.chmod.is_some() {
                edits.push(IndexEdit::Worktree {
                    path,
                    executable: args.chmod.as_deref().map(|mode| mode == "+x"),
                });
            }
            if skip_worktree.is_some() || assume_unchanged.is_some() {
                edits.push(IndexEdit::Flags {
                    path,
                    skip_worktree,
                    assume_unchanged,
                });
            }
        }
    }
    repo.update_index(
        &edits,
        UpdateIndexOptions {
            add: args.add,
            remove: args.remove,
        },
    )?;
    Ok(())
}

fn flag(set: bool, clear: bool) -> Option<bool> {
    (set || clear).then_some(set)
}

fn similarity(value: &str) -> std::result::Result<u8, String> {
    crate::rename_threshold(value).map_err(|error| error.to_string())
}

fn diff_tree(
    repo: &Repository,
    directory: &Path,
    args: &DiffTreeArgs,
    out: &mut impl Write,
) -> Result<()> {
    let paths = investigation::paths(repo, directory, &args.paths)?;
    let options = TreeDiffOptions {
        recursive: args.recursive,
        root: args.root,
        renames: args.rename,
        paths: &paths,
    };
    match args.revisions.as_slice() {
        [old, new] => print_tree(
            repo,
            repo.diff_tree(
                TreeDiffInput::Trees(os_bytes(old)?, os_bytes(new)?),
                &options,
            )?,
            args,
            out,
        )?,
        [commit] => print_tree(
            repo,
            repo.diff_tree(TreeDiffInput::Commit(os_bytes(commit)?), &options)?,
            args,
            out,
        )?,
        [] => {}
        _ => return Err("diff-tree takes at most two revisions".into()),
    }
    if args.stdin {
        let mut input = io::stdin().lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            if std::io::Read::take(&mut input, 65_537).read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if line.len() > 65_536 {
                return Err("diff-tree stdin record exceeds 64 KiB".into());
            }
            let mut words = line
                .split(|byte| byte.is_ascii_whitespace())
                .filter(|word| !word.is_empty());
            let first = words
                .next()
                .and_then(|word| ObjectId::from_hex(word).ok())
                .filter(|id| {
                    id.as_bytes().len() * 2
                        == if repo.object_format_name() == "sha256" {
                            64
                        } else {
                            40
                        }
                });
            let Some(first) = first else {
                out.write_all(&line)?;
                out.flush()?;
                continue;
            };
            let ids = std::iter::once(Ok(first))
                .chain(words.map(ObjectId::from_hex))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            print_tree(
                repo,
                repo.diff_tree(TreeDiffInput::Stdin(&ids), &options)?,
                args,
                out,
            )?;
            out.flush()?;
        }
    }
    Ok(())
}

fn print_tree(
    repo: &Repository,
    diff: TreeDiff,
    args: &DiffTreeArgs,
    out: &mut impl Write,
) -> Result<()> {
    let explicit_trees = diff.header.len() == 2;
    if explicit_trees || !args.no_commit_id && !diff.rows.is_empty() && !diff.header.is_empty() {
        for (i, id) in diff.header.iter().enumerate() {
            if i != 0 {
                out.write_all(b" ")?;
            }
            write!(out, "{id}")?;
        }
        out.write_all(terminator(args.output.nul && !explicit_trees))?;
    }
    print_diff(repo, &diff.rows, &args.output, out)
}

fn diff_status(
    repo: &Repository,
    rows: &[RawDiff],
    output: &DiffOutput,
    status: &DiffStatus,
    out: &mut impl Write,
) -> Result<u8> {
    if !status.quiet {
        print_diff(repo, rows, output, out)?;
    }
    Ok(u8::from(
        (status.quiet || status.exit_code) && !rows.is_empty(),
    ))
}

fn print_diff(
    repo: &Repository,
    rows: &[RawDiff],
    output: &DiffOutput,
    out: &mut impl Write,
) -> Result<()> {
    let hash = if repo.object_format_name() == "sha256" {
        rgit_core::store::HashKind::Sha256
    } else {
        rgit_core::store::HashKind::Sha1
    };
    let null = ObjectId::null(hash);
    for row in rows {
        if !output.name_only {
            if !output.name_status {
                let (old_mode, old_id) = row
                    .old
                    .map_or((0, null), |version| (version.mode, version.id));
                let (new_mode, new_id) = row
                    .new
                    .map_or((0, null), |version| (version.mode, version.id));
                write!(out, ":{old_mode:06o} {new_mode:06o} {old_id} {new_id} ")?;
            }
            write!(out, "{}", char::from(row.status))?;
            if let Some(similarity) = row.similarity {
                write!(out, "{similarity:03}")?;
            }
            out.write_all(if output.nul { b"\0" } else { b"\t" })?;
            if let Some(from) = &row.from {
                if output.nul {
                    write_entry_path(out, from, true, false)?;
                } else {
                    crate::write_quoted_path(out, from, false, false)?;
                    out.write_all(b"\t")?;
                }
            }
        }
        write_entry_path(out, &row.path, output.nul, false)?;
    }
    Ok(())
}

fn terminator(nul: bool) -> &'static [u8] {
    if nul { b"\0" } else { b"\n" }
}

fn check_ref(directory: &Path, args: &CheckRefFormatArgs, out: &mut impl Write) -> Result<u8> {
    use rgit_core::ref_validation::{branch_name, ref_name};

    let raw = os_bytes(&args.name)?;
    if args.branch {
        let Some(name) = branch_name(directory, raw.as_ref())? else {
            eprintln!("fatal: '{}' is not a valid branch name", raw);
            return Ok(128);
        };
        out.write_all(&name)?;
        out.write_all(b"\n")?;
        return Ok(0);
    }

    let Some(name) = ref_name(
        raw.as_ref(),
        args.normalize,
        args.allow_onelevel,
        args.refspec_pattern,
    ) else {
        return Ok(1);
    };
    if args.normalize {
        out.write_all(&name)?;
        out.write_all(b"\n")?;
    }
    Ok(0)
}
