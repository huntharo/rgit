//! Arguments and byte-oriented output for tree/index plumbing.

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::Path;

use clap::{Args, Subcommand};
use rgit_core::diff_plumbing::{RawDiff, TreeDiff, TreeDiffInput, TreeDiffOptions};
use rgit_core::log_show::CommitDiff;
use rgit_core::range_diff::RangeCommit;
use rgit_core::write::{IndexEdit, MergeTree, ReadTreeMode, RefreshIssue, UpdateIndexOptions};
use rgit_core::{ObjectId, Repository};

use crate::{Command, Result, investigation, os_bytes, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum TreePlumbingCommand {
    /// Check selected index paths. External merge programs are unsupported.
    MergeIndex(Box<MergeIndexArgs>),
    /// Merge two commit trees without touching the index or worktree.
    MergeTree(Box<MergeTreeArgs>),
    /// Compare two versions of a commit series.
    RangeDiff(Box<RangeDiffArgs>),
    /// Store a tree for the current index.
    WriteTree(Box<WriteTreeArgs>),
    /// Load or merge trees into the index.
    ReadTree(Box<ReadTreeArgs>),
    /// Edit the index atomically.
    UpdateIndex(Box<UpdateIndexArgs>),
    /// Compare trees or a commit and its parent.
    DiffTree(Box<DiffTreeArgs>),
    /// Render NUL-delimited raw diff records from standard input.
    DiffPairs(Box<DiffPairsArgs>),
    /// Check for differences without launching an external comparison tool.
    Difftool(Box<DiffToolArgs>),
    /// Compare a tree with the index or working tree.
    DiffIndex(Box<DiffIndexArgs>),
    /// Compare the index with tracked worktree files.
    DiffFiles(Box<DiffFilesArgs>),
    /// Validate and optionally normalize a reference name.
    CheckRefFormat(Box<CheckRefFormatArgs>),
}

#[derive(Args)]
pub struct MergeIndexArgs {
    #[arg(short = 'o')]
    one_shot: bool,
    #[arg(short = 'q')]
    quiet: bool,
    program: OsString,
    #[arg(short = 'a', conflicts_with = "paths")]
    all: bool,
    #[arg(required_unless_present = "all")]
    paths: Vec<OsString>,
}

#[derive(Args)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct MergeTreeArgs {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(long, required = true)]
    write_tree: bool,
    #[arg(long)]
    allow_unrelated_histories: bool,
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
    #[arg(short = 'X', long = "strategy-option", value_name = "option")]
    strategy_options: Vec<OsString>,
    left: OsString,
    right: OsString,
}

impl MergeTreeArgs {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut quiet = crate::shared_args::QuietArg::default();
        let mut write_tree = false;
        let mut allow_unrelated_histories = false;
        let mut merge_base: Option<OsString> = None;
        let mut name_only = false;
        let mut messages = false;
        let mut no_messages = false;
        let mut nul = false;
        let mut strategy_options = Vec::new();
        let mut left: Option<OsString> = None;
        let mut right: Option<OsString> = None;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                if left.is_none() {
                    left = Some(arg.clone());
                } else if right.is_none() {
                    right = Some(arg.clone());
                } else {
                    return None;
                }
                continue;
            }
            if let Some(base) = s.strip_prefix("--merge-base=") {
                if merge_base.is_some() {
                    return None;
                }
                merge_base = Some(OsString::from(base));
                continue;
            }
            if let Some(opt) = s.strip_prefix("--strategy-option=") {
                strategy_options.push(OsString::from(opt));
                continue;
            }
            if let Some(opt) = s.strip_prefix("-X")
                && !opt.is_empty()
            {
                strategy_options.push(OsString::from(opt));
                continue;
            }
            match s {
                "--write-tree" => {
                    if write_tree {
                        return None;
                    }
                    write_tree = true;
                }
                "--allow-unrelated-histories" => {
                    if allow_unrelated_histories {
                        return None;
                    }
                    allow_unrelated_histories = true;
                }
                "--merge-base" => {
                    if merge_base.is_some() {
                        return None;
                    }
                    let val = iter.next()?;
                    if val.to_str().is_some_and(|v| v.starts_with('-')) {
                        return None;
                    }
                    merge_base = Some(val.clone());
                }
                "-X" | "--strategy-option" => {
                    let val = iter.next()?;
                    if val.to_str().is_some_and(|v| v.starts_with('-')) {
                        return None;
                    }
                    strategy_options.push(val.clone());
                }
                "--name-only" => {
                    if name_only {
                        return None;
                    }
                    name_only = true;
                }
                "--messages" => {
                    if messages || no_messages {
                        return None;
                    }
                    messages = true;
                }
                "--no-messages" => {
                    if no_messages || messages {
                        return None;
                    }
                    no_messages = true;
                }
                "-z" => {
                    if nul {
                        return None;
                    }
                    nul = true;
                }
                "-q" | "--quiet" => {
                    quiet.quiet = true;
                    quiet.no_quiet = false;
                }
                "--no-quiet" => {
                    quiet.no_quiet = true;
                    quiet.quiet = false;
                }
                _ => return None,
            }
        }
        if !write_tree {
            return None;
        }
        Some(Self {
            quiet,
            write_tree,
            allow_unrelated_histories,
            merge_base,
            name_only,
            messages,
            no_messages,
            nul,
            strategy_options,
            left: left?,
            right: right?,
        })
    }
}

#[derive(Args)]
pub struct RangeDiffArgs {
    #[command(flatten)]
    patch_toggle: crate::shared_args::PatchToggleArgs,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[command(flatten)]
    abbrev: crate::shared_args::AbbrevArgs,
    #[command(flatten)]
    nul: crate::shared_args::NulArg,
    #[command(flatten)]
    extra: Box<RangeDiffExtraArgs>,
    #[arg(required = true, num_args = 1..=3)]
    ranges: Vec<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct RangeDiffExtraArgs {
    #[arg(long)]
    stat: bool,
    #[arg(long, value_name = "PERCENT", default_value_t = 60, value_parser = clap::value_parser!(u32).range(0..=100))]
    creation_factor: u32,
    #[arg(long, overrides_with = "no_dual_color")]
    dual_color: bool,
    #[arg(long, overrides_with = "dual_color")]
    no_dual_color: bool,
    #[arg(long, conflicts_with = "right_only")]
    left_only: bool,
    #[arg(long, conflicts_with = "left_only")]
    right_only: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "", overrides_with = "no_notes")]
    notes: Option<OsString>,
    #[arg(long, overrides_with = "notes")]
    no_notes: bool,
}

#[derive(Args)]
pub(crate) struct DiffPairsArgs {
    #[command(flatten)]
    output: DiffOutput,
    #[command(flatten)]
    status: DiffStatus,
    #[command(flatten)]
    extra: Box<DiffPairsExtra>,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffPairsExtra {
    #[arg(long)]
    shortstat: bool,
    #[arg(long)]
    summary: bool,
    #[arg(long)]
    full_index: bool,
    #[arg(long)]
    binary: bool,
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
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
    #[arg(long)]
    no_sparse_checkout: bool,
    #[command(flatten)]
    recursion: crate::submodule_cli::Recursion,
    #[arg(short = 'n', long)]
    dry_run: bool,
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
    #[arg(num_args = 0..=8)]
    revisions: Vec<OsString>,
}

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
pub struct UpdateIndexArgs {
    #[command(flatten)]
    refresh: UpdateIndexRefresh,
    #[command(flatten)]
    edit: UpdateIndexEdit,
    #[command(flatten)]
    flags: UpdateIndexFlags,
    #[command(flatten)]
    extensions: UpdateIndexExtensions,
}

#[derive(Args)]
#[group(skip)]
struct UpdateIndexRefresh {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    /// Re-stage paths already changed in the index relative to HEAD.
    #[arg(short = 'g', long, conflicts_with_all = ["index_info","cacheinfo","refresh","really_refresh","force_remove","unresolve","chmod","skip_worktree","no_skip_worktree","assume_unchanged","no_assume_unchanged"])]
    again: bool,
    #[arg(long)]
    verbose: bool,
    #[arg(long)]
    ignore_missing: bool,
    #[arg(long)]
    ignore_submodules: bool,
    #[arg(long)]
    unmerged: bool,
    #[arg(long, overrides_with = "index_version")]
    show_index_version: bool,
    #[arg(long, conflicts_with_all = [
        "refresh", "index_version", "index_info", "add", "remove", "force_remove", "cacheinfo", "chmod",
        "skip_worktree", "no_skip_worktree", "assume_unchanged", "no_assume_unchanged", "paths"
    ])]
    really_refresh: bool,
    #[arg(long, value_parser = clap::value_parser!(u8).range(2..=4), conflicts_with_all = ["refresh", "index_info"])]
    index_version: Option<u8>,
}

#[derive(Args)]
#[group(skip)]
struct UpdateIndexEdit {
    #[arg(long, conflicts_with_all = [
        "index_info", "add", "remove", "force_remove", "cacheinfo", "chmod",
        "skip_worktree", "no_skip_worktree", "assume_unchanged", "no_assume_unchanged", "paths"
    ])]
    refresh: bool,
    #[arg(long, conflicts_with_all = [
        "remove", "force_remove", "cacheinfo", "chmod", "skip_worktree",
        "no_skip_worktree", "assume_unchanged", "no_assume_unchanged", "paths"
    ])]
    index_info: bool,
    #[arg(short = 'z', requires = "index_info")]
    nul: bool,
    #[arg(long)]
    add: bool,
    #[arg(long)]
    remove: bool,
    #[arg(long, conflicts_with_all = ["chmod", "skip_worktree", "no_skip_worktree", "assume_unchanged", "no_assume_unchanged"])]
    force_remove: bool,
    /// Restore conflict stages recorded in the resolve-undo extension.
    #[arg(long, conflicts_with_all = [
        "refresh", "index_info", "force_remove", "chmod", "skip_worktree",
        "no_skip_worktree", "assume_unchanged", "no_assume_unchanged"
    ])]
    unresolve: bool,
}

#[derive(Args)]
#[group(skip)]
struct UpdateIndexFlags {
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
}

#[derive(Args)]
#[group(skip)]
struct UpdateIndexExtensions {
    #[arg(long, overrides_with = "no_split_index")]
    split_index: bool,
    #[arg(long, overrides_with = "split_index")]
    no_split_index: bool,
    #[arg(long, overrides_with_all = ["no_untracked_cache", "force_untracked_cache", "test_untracked_cache"])]
    untracked_cache: bool,
    #[arg(long, overrides_with_all = ["untracked_cache", "force_untracked_cache", "test_untracked_cache"])]
    no_untracked_cache: bool,
    #[arg(long, overrides_with_all = ["untracked_cache", "no_untracked_cache", "test_untracked_cache"])]
    force_untracked_cache: bool,
    #[arg(long, overrides_with_all = ["untracked_cache", "no_untracked_cache", "force_untracked_cache"])]
    test_untracked_cache: bool,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct DiffTreeArgs {
    #[command(flatten)]
    output: DiffOutput,
    #[command(flatten)]
    status: DiffStatus,
    #[command(flatten)]
    mode: DiffTreeMode,
    #[command(flatten)]
    similarity: Box<crate::diff_cli::SimilarityArgs>,
    #[command(flatten)]
    input: DiffTreeInputArgs,
}

#[derive(Args)]
#[group(skip)]
struct DiffTreeMode {
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
    #[arg(long)]
    shortstat: bool,
    #[arg(long)]
    summary: bool,
    #[command(flatten)]
    filter: crate::diff_cli::DiffFilterArgs,
    #[arg(short = 'r')]
    recursive: bool,
    #[arg(long)]
    merge_base: bool,
    #[arg(short = 'R')]
    reverse: bool,
    #[arg(long)]
    remerge_diff: bool,
    #[arg(long)]
    root: bool,
    #[arg(long)]
    no_commit_id: bool,
    #[arg(short = 'M', long = "find-renames", num_args = 0..=1, require_equals = true, default_missing_value = "50%", value_parser = similarity)]
    rename: Option<u8>,
}

#[derive(Args)]
#[group(skip)]
struct DiffTreeInputArgs {
    #[arg(short = 't')]
    show_trees: bool,
    #[arg(long)]
    find_object: Option<OsString>,
    #[arg(short='c', conflicts_with_all=["stdin","remerge_diff"], overrides_with="cc")]
    combined: bool,
    #[arg(long, conflicts_with_all=["stdin","remerge_diff"], overrides_with="combined")]
    cc: bool,
    #[arg(long, conflicts_with = "stdin")]
    format: Option<String>,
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
    #[arg(short = 'M', long = "find-renames", num_args = 0..=1, require_equals = true, default_missing_value = "50%", value_parser = similarity)]
    rename: Option<u8>,
    #[command(flatten)]
    similarity: Box<crate::diff_cli::SimilarityArgs>,
    #[arg(long)]
    merge_base: bool,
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
pub(crate) struct DiffToolArgs {
    #[arg(short = 'y', long)]
    no_prompt: bool,
    #[arg(short = 't', long)]
    tool: Option<OsString>,
    #[arg(short = 'x', long)]
    extcmd: Option<OsString>,
    #[arg(short = 'd', long)]
    dir_diff: bool,
    #[arg(long)]
    cached: bool,
    #[arg(long)]
    trust_exit_code: bool,
    #[arg(num_args=0..=2)]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args, Default)]
pub(crate) struct DiffOutput {
    #[command(flatten)]
    format: DiffFormat,
    #[command(flatten)]
    summary: DiffSummary,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffFormat {
    #[command(flatten)]
    prefixes: crate::diff_cli::PatchPrefixes,
    #[command(flatten)]
    patch_toggle: crate::shared_args::PatchToggleArgs,
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long)]
    max_depth: Option<i32>,
    #[arg(long, overrides_with = "no_abbrev")]
    abbrev: Option<usize>,
    #[arg(long, overrides_with = "abbrev")]
    no_abbrev: bool,
    #[arg(long, overrides_with = "no_indent_heuristic")]
    indent_heuristic: bool,
    #[arg(long, overrides_with = "indent_heuristic")]
    no_indent_heuristic: bool,
}

impl DiffFormat {
    fn patch(&self) -> bool {
        self.patch_toggle.patch && !self.patch_toggle.no_patch
    }
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffSummary {
    // Raw is the default unless a narrower display format is selected.
    #[arg(long = "raw")]
    raw: bool,
    #[arg(long)]
    numstat: bool,
    #[arg(long)]
    stat: bool,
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
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
}

impl DiffStatus {
    fn is_quiet(&self) -> bool {
        self.quiet.is_quiet()
    }
}

#[derive(Args)]
pub struct CheckRefFormatArgs {
    #[arg(long, conflicts_with = "branch", overrides_with = "_no_allow_onelevel")]
    allow_onelevel: bool,
    #[arg(
        long = "no-allow-onelevel",
        conflicts_with = "branch",
        overrides_with = "allow_onelevel"
    )]
    _no_allow_onelevel: bool,
    #[arg(long, conflicts_with = "branch")]
    refspec_pattern: bool,
    #[arg(long, conflicts_with = "branch")]
    normalize: bool,
    #[arg(long)]
    branch: bool,
    #[arg(allow_hyphen_values = true)]
    name: OsString,
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::TreePlumbing(command) = command else {
        return Ok(None);
    };
    let repo = || Repository::discover_scripting(directory);
    let status = match command {
        TreePlumbingCommand::MergeIndex(args) => {
            let repo = repo()?;
            let paths = bytes(&args.paths)?;
            if let Some(missing) = repo.merge_index_missing_path(&paths)? {
                diagnostic!(
                    "fatal: git merge-index: {} not in the cache",
                    rgit_core::BStr::new(missing)
                );
                128
            } else {
                0
            }
        }
        TreePlumbingCommand::MergeTree(args) => {
            let options = args
                .strategy_options
                .iter()
                .map(|opt| os_bytes(opt).map(AsRef::as_ref))
                .collect::<Result<Vec<_>>>()?;
            let result = repo()?.merge_tree_with_options(
                os_bytes(&args.left)?,
                os_bytes(&args.right)?,
                args.merge_base.as_deref().map(os_bytes).transpose()?,
                args.allow_unrelated_histories,
                &options,
            )?;
            merge_tree_output(args, &result, out)?
        }
        TreePlumbingCommand::RangeDiff(args) => {
            if args.extra.notes.is_some() {
                return Err("range-diff --notes is unsupported".into());
            }
            let repo = repo()?;
            let color = args
                .color
                .mode(b"diff", directory, Some(&repo), overrides)?
                .enabled()
                || (args.extra.dual_color && !args.extra.no_dual_color);
            let hex_len = repo.object_hash().byte_len() * 2;
            let (abbrev, no_abbrev) = match args.abbrev.requested(hex_len)? {
                Some(None) => (None, true),
                Some(Some(0)) => (None, false),
                Some(Some(n)) => (Some(n), false),
                None => (None, false),
            };
            let rd_opts = rgit_core::range_diff::RangeDiffOptions {
                creation_factor: args.extra.creation_factor,
                abbrev,
                no_abbrev,
                left_only: args.extra.left_only,
                right_only: args.extra.right_only,
            };
            let pairs = match repo.range_diff_with_options(&bytes(&args.ranges)?, &rd_opts) {
                Err(rgit_core::Error::InvalidRangeDiff) => {
                    diagnostic!("fatal: need two commit ranges");
                    return Ok(Some(129));
                }
                pairs => pairs?,
            };
            if args.quiet.is_quiet() {
                return Ok(Some(0));
            }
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
            let suppress_patch = args.patch_toggle.no_patch || args.quiet.is_quiet();
            let show_patch = !suppress_patch && (!args.extra.stat || args.patch_toggle.patch);
            let term = terminator(args.nul.nul);
            for pair in pairs {
                let subject = pair
                    .left
                    .as_ref()
                    .or(pair.right.as_ref())
                    .map(|commit| commit.subject.as_slice())
                    .unwrap_or_default();
                if color {
                    match pair.status {
                        b'=' => {
                            out.write_all(b"\x1b[33m")?;
                            range_label(out, pair.left.as_ref(), width, abbreviation)?;
                            out.write_all(b" = ")?;
                            range_label(out, pair.right.as_ref(), width, abbreviation)?;
                            out.write_all(b" ")?;
                            out.write_all(subject)?;
                            out.write_all(b"\x1b[m")?;
                            out.write_all(term)?;
                        }
                        b'<' => {
                            out.write_all(b"\x1b[31m")?;
                            range_label(out, pair.left.as_ref(), width, abbreviation)?;
                            out.write_all(b" < ")?;
                            range_label(out, pair.right.as_ref(), width, abbreviation)?;
                            out.write_all(b" ")?;
                            out.write_all(subject)?;
                            out.write_all(b"\x1b[m")?;
                            out.write_all(term)?;
                        }
                        b'>' => {
                            out.write_all(b"\x1b[32m")?;
                            range_label(out, pair.left.as_ref(), width, abbreviation)?;
                            out.write_all(b" > ")?;
                            range_label(out, pair.right.as_ref(), width, abbreviation)?;
                            out.write_all(b" ")?;
                            out.write_all(subject)?;
                            out.write_all(b"\x1b[m")?;
                            out.write_all(term)?;
                        }
                        _ => {
                            out.write_all(b"\x1b[31m")?;
                            range_label(out, pair.left.as_ref(), width, abbreviation)?;
                            out.write_all(b" \x1b[m\x1b[33m")?;
                            out.write_all(&[pair.status])?;
                            out.write_all(b"\x1b[m\x1b[32m ")?;
                            range_label(out, pair.right.as_ref(), width, abbreviation)?;
                            out.write_all(b"\x1b[m\x1b[33m ")?;
                            out.write_all(subject)?;
                            out.write_all(b"\x1b[m")?;
                            out.write_all(term)?;
                        }
                    }
                } else {
                    range_label(out, pair.left.as_ref(), width, abbreviation)?;
                    write!(out, " {} ", char::from(pair.status))?;
                    range_label(out, pair.right.as_ref(), width, abbreviation)?;
                    out.write_all(b" ")?;
                    out.write_all(subject)?;
                    out.write_all(term)?;
                }
                if args.extra.stat && !suppress_patch && !pair.diff.is_empty() {
                    write_range_diff_stat(out, &pair.diff)?;
                }
                if show_patch {
                    if color {
                        write_colored_range_diff(out, &pair.diff)?;
                    } else {
                        out.write_all(&pair.diff)?;
                    }
                }
            }
            0
        }
        TreePlumbingCommand::WriteTree(args) => {
            let prefix = args.prefix.as_deref().map(os_bytes).transpose()?;
            match (
                prefix,
                repo()?.write_tree(args.missing_ok, prefix.map(AsRef::as_ref)),
            ) {
                (_, Ok(tree)) => writeln!(out, "{tree}")?,
                // Git treats a literal dot as a missing tree component. Keep
                // the core path check and all other unsafe-path diagnostics.
                (Some(prefix), Err(rgit_core::Error::InvalidPath(path))) if path == b"." => {
                    diagnostic!("fatal: git-write-tree: prefix {} not found", prefix);
                    return Ok(Some(128));
                }
                (_, Err(error)) => return Err(error.into()),
            }
            0
        }
        TreePlumbingCommand::ReadTree(args) => {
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
            let repo = repo()?;
            let alternate = rgit_core::environment::var_os("GIT_INDEX_FILE")
                .map(|name| -> Result<Vec<u8>> {
                    let full = directory.join(name);
                    let root =
                        dunce::canonicalize(repo.work_dir().unwrap_or_else(|| repo.git_dir()))?;
                    let parent = full.parent().ok_or("missing alternate index parent")?;
                    let full = dunce::canonicalize(parent)?
                        .join(full.file_name().ok_or("missing alternate index name")?);
                    let rel = full
                        .strip_prefix(&root)?
                        .components()
                        .collect::<std::path::PathBuf>();
                    let bytes = os_bytes(rel.as_os_str())?.to_vec();
                    #[cfg(windows)]
                    let bytes = bytes
                        .into_iter()
                        .map(|b| if b == b'\\' { b'/' } else { b })
                        .collect();
                    Ok(bytes)
                })
                .transpose()?;
            let _ = (args.quiet.is_quiet(), args.verbose.is_verbose());
            repo.read_tree_with_options(
                mode,
                &bytes(&args.revisions)?,
                rgit_core::write::ReadTreeOptions {
                    update_worktree: args.update,
                    dry_run: args.dry_run,
                    recursive: args.recursion.recurse_submodules,
                    no_sparse_checkout: args.no_sparse_checkout,
                    index_file: alternate.as_deref(),
                },
            )?;
            0
        }
        TreePlumbingCommand::UpdateIndex(args) => {
            let repo = repo()?;
            if args.refresh.show_index_version {
                writeln!(out, "{}", repo.on_disk_index_version()?)?;
            }
            if args.extensions.test_untracked_cache {
                let probe = repo.test_untracked_cache()?;
                let mut message = b"Testing mtime in '".to_vec();
                message.extend_from_slice(&probe.worktree);
                message.extend_from_slice(b"' ...");
                message.extend(std::iter::repeat_n(
                    b'.',
                    if probe.ok { 3 } else { probe.passed },
                ));
                message.extend_from_slice(if probe.ok { b" OK\n" } else { b" FAILED\n" });
                crate::runner::Stderr.write_all(&message)?;
                u8::from(!probe.ok)
            } else if args.edit.refresh || args.refresh.really_refresh {
                let issues = repo.refresh_index_with_options(rgit_core::write::RefreshOptions {
                    really: args.refresh.really_refresh,
                    unmerged: args.refresh.unmerged,
                    ignore_submodules: args.refresh.ignore_submodules,
                    ignore_missing: args.refresh.ignore_missing,
                })?;
                if args.refresh.quiet.is_quiet() {
                    0
                } else {
                    for issue in &issues {
                        let (path, message) = match issue {
                            RefreshIssue::NeedsUpdate(path) => {
                                (path, b": needs update\n".as_slice())
                            }
                            RefreshIssue::NeedsMerge(path) => (path, b": needs merge\n".as_slice()),
                        };
                        out.write_all(path)?;
                        out.write_all(message)?;
                    }
                    u8::from(!issues.is_empty())
                }
            } else {
                update_index(&repo, directory, args, out)?;
                0
            }
        }
        TreePlumbingCommand::DiffPairs(args) => {
            diff_pairs(&repo()?, directory, overrides, args, out)?
        }
        TreePlumbingCommand::Difftool(args) => {
            use rgit_core::DiffSource;
            let repo = repo()?;
            let source = match (args.cached, args.revisions.as_slice()) {
                (false, []) => DiffSource::IndexToWorktree,
                (true, []) => DiffSource::HeadToIndex,
                (true, [r]) => DiffSource::TreeToIndex(os_bytes(r)?),
                (false, [r]) => DiffSource::TreeToWorktree(os_bytes(r)?),
                (false, [a, b]) => DiffSource::Trees(os_bytes(a)?, os_bytes(b)?),
                _ => return Err("difftool --cached accepts at most one revision".into()),
            };
            let paths = investigation::pathspecs(&repo, directory, &args.paths)?;
            if !repo
                .diff_with_options(source, &paths, rgit_core::log_show::HistoryDiff::None, None)?
                .0
                .is_empty()
            {
                return Err("unsupported capability: difftool external execution".into());
            }
            0
        }
        TreePlumbingCommand::DiffTree(args) => {
            let similarity = args.similarity.options()?;
            let (status, warning) = similarity
                .with_rename_warnings(|| diff_tree(&repo()?, directory, args, similarity, out))?;
            if !args.status.is_quiet() {
                crate::diff_cli::warn_rename_limit(warning);
            }
            status
        }
        TreePlumbingCommand::DiffIndex(args) => {
            let repo = repo()?;
            if args.output.format.max_depth.is_some_and(|d| d >= 0) {
                return Err("max-depth is not supported for index diffs".into());
            }
            let base;
            let revision = if args.merge_base {
                base = crate::diff_cli::merge_base(
                    &repo,
                    os_bytes(&args.revision)?,
                    rgit_core::BStr::new(b"HEAD"),
                )?;
                rgit_core::BStr::new(base.as_bytes())
            } else {
                os_bytes(&args.revision)?
            };
            if args.output.format.patch() {
                let source = if args.cached {
                    rgit_core::DiffSource::TreeToIndex(revision)
                } else {
                    rgit_core::DiffSource::TreeToWorktree(revision)
                };
                return Ok(Some(print_patch(
                    &repo,
                    source,
                    &investigation::pathspecs(&repo, directory, &args.paths)?,
                    &args.output,
                    &args.status,
                    (args.rename, args.similarity.options()?),
                    out,
                )?));
            }
            let rows = repo.diff_index_with_similarity(
                Some(revision),
                &investigation::pathspecs(&repo, directory, &args.paths)?,
                args.cached,
                args.output.stats() && !args.status.is_quiet(),
                args.rename,
                args.similarity.options()?,
            )?;
            diff_status(&repo, rows, &args.output, &args.status, out)?
        }
        TreePlumbingCommand::DiffFiles(args) => {
            let repo = repo()?;
            if args.output.format.max_depth.is_some_and(|d| d >= 0) {
                return Err("max-depth is not supported for worktree diffs".into());
            }
            if args.output.format.patch() {
                return Ok(Some(print_patch(
                    &repo,
                    rgit_core::DiffSource::IndexToWorktree,
                    &investigation::pathspecs(&repo, directory, &args.paths)?,
                    &args.output,
                    &args.status,
                    Default::default(),
                    out,
                )?));
            }
            let rows = repo.diff_index_files(
                None,
                &investigation::pathspecs(&repo, directory, &args.paths)?,
                false,
                args.output.stats() && !args.status.is_quiet(),
            )?;
            diff_status(&repo, rows, &args.output, &args.status, out)?
        }
        TreePlumbingCommand::CheckRefFormat(args) => check_ref(directory, args, out)?,
    };
    Ok(Some(status))
}

fn bytes(args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    args.iter().map(|arg| Ok(os_bytes(arg)?.to_vec())).collect()
}

fn merge_tree_output(args: &MergeTreeArgs, result: &MergeTree, out: &mut impl Write) -> Result<u8> {
    let conflicts = !result.conflicts.is_empty();
    if args.quiet.is_quiet() {
        return Ok(u8::from(conflicts));
    }
    let term = terminator(args.nul);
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

fn write_range_diff_stat(out: &mut impl Write, diff: &[u8]) -> Result<()> {
    let mut sections: Vec<(Vec<u8>, usize, usize)> = Vec::new();
    for raw in diff.split_inclusive(|&b| b == b'\n') {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        if let Some(section) = line.strip_prefix(b"    @@ ") {
            if sections.last().is_none_or(|(name, _, _)| name != section) {
                sections.push((section.to_vec(), 0, 0));
            }
        } else if let Some((_, adds, dels)) = sections.last_mut() {
            if line.starts_with(b"    +") {
                *adds += 1;
            } else if line.starts_with(b"    -") {
                *dels += 1;
            }
        }
    }
    let mut total_add = 0usize;
    let mut total_del = 0usize;
    let mut changed = 0usize;
    for (name, adds, dels) in &sections {
        if *adds == 0 && *dels == 0 {
            continue;
        }
        changed += 1;
        total_add += *adds;
        total_del += *dels;
        let total = adds + dels;
        out.write_all(b" ")?;
        out.write_all(name)?;
        writeln!(
            out,
            " | {total} {}{}",
            "+".repeat((*adds).min(40)),
            "-".repeat((*dels).min(40))
        )?;
    }
    if changed > 0 {
        let plural = if changed == 1 { "" } else { "s" };
        writeln!(
            out,
            " {changed} file{plural} changed, {total_add} insertions(+), {total_del} deletions(-)"
        )?;
    }
    Ok(())
}

fn write_colored_range_diff(out: &mut impl Write, diff: &[u8]) -> Result<()> {
    for raw in diff.split_inclusive(|&byte| byte == b'\n') {
        let (line, nl) = match raw.strip_suffix(b"\n") {
            Some(stripped) => (stripped, true),
            None => (raw, false),
        };
        if let Some(section) = line.strip_prefix(b"    @@ ") {
            out.write_all(b"    \x1b[7m\x1b[36m@@\x1b[m \x1b[m")?;
            out.write_all(section)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    --") {
            out.write_all(b"    \x1b[7m\x1b[31m-\x1b[m\x1b[2;31m-")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    -+") {
            out.write_all(b"    \x1b[7m\x1b[31m-\x1b[m\x1b[2;32m+")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    +-") {
            out.write_all(b"    \x1b[7m\x1b[32m+\x1b[m\x1b[1;31m-")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    ++") {
            out.write_all(b"    \x1b[7m\x1b[32m+\x1b[m\x1b[1;32m+")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    -") {
            out.write_all(b"    \x1b[31m-")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"    +") {
            out.write_all(b"    \x1b[32m+")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"     -") {
            out.write_all(b"    \x1b[31m -")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else if let Some(rest) = line.strip_prefix(b"     +") {
            out.write_all(b"    \x1b[32m +")?;
            out.write_all(rest)?;
            out.write_all(b"\x1b[m")?;
        } else {
            out.write_all(line)?;
            out.write_all(b"\x1b[m")?;
        }
        if nl {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn update_index(
    repo: &Repository,
    directory: &Path,
    args: &UpdateIndexArgs,
    out: &mut impl Write,
) -> Result<()> {
    if args.edit.index_info {
        const INPUT_LIMIT: usize = 64 * 1024 * 1024;
        let mut input = Vec::new();
        crate::runner::stdin()
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut input)?;
        if input.len() > INPUT_LIMIT {
            return Err("update-index --index-info input exceeds 64 MiB".into());
        }
        return Ok(repo.update_index_info(&input, args.edit.nul)?);
    }
    let again = args
        .refresh
        .again
        .then(|| investigation::pathspecs(repo, directory, &args.extensions.paths))
        .transpose()?;
    let mut operands = if args.refresh.again {
        &[][..]
    } else {
        args.extensions.paths.as_slice()
    };
    let mut cache = bytes(&args.flags.cacheinfo)?;
    // The original spelling consumes mode, object and path as separate arguments.
    if let Some(mode) = cache.last_mut()
        && !mode.contains(&b',')
        && operands.len() >= 2
    {
        mode.push(b',');
        mode.extend_from_slice(os_bytes(&args.extensions.paths[0])?);
        mode.push(b',');
        mode.extend_from_slice(os_bytes(&args.extensions.paths[1])?);
        operands = &operands[2..];
    }
    let mut paths = Vec::new();
    for path in investigation::paths(repo, directory, operands)? {
        if path == b"."
            || path.ends_with(b"/")
            || path
                .split(|b| *b == b'/')
                .any(|part| part.eq_ignore_ascii_case(b".git"))
        {
            let mut err = crate::runner::Stderr;
            err.write_all(b"Ignoring path ")?;
            if path != b"." {
                err.write_all(&path)?;
            }
            writeln!(err)?;
        } else {
            paths.push(path);
        }
    }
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
    let skip_worktree = flag(args.flags.skip_worktree, args.flags.no_skip_worktree);
    let assume_unchanged = flag(args.flags.assume_unchanged, args.flags.no_assume_unchanged);
    for path in &paths {
        if args.edit.unresolve {
            edits.push(IndexEdit::Unresolve(path));
        } else if args.edit.force_remove {
            edits.push(IndexEdit::Remove(path));
        } else {
            if (skip_worktree.is_none() && assume_unchanged.is_none()) || args.flags.chmod.is_some()
            {
                edits.push(IndexEdit::Worktree {
                    path,
                    executable: args.flags.chmod.as_deref().map(|mode| mode == "+x"),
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
    let split = match (args.extensions.split_index, args.extensions.no_split_index) {
        (true, _) => rgit_core::SplitRequest::Enable,
        (_, true) => rgit_core::SplitRequest::Disable,
        _ => rgit_core::SplitRequest::Config,
    };
    let untracked = if args.extensions.untracked_cache || args.extensions.force_untracked_cache {
        rgit_core::UntrackedRequest::Enable
    } else if args.extensions.no_untracked_cache {
        rgit_core::UntrackedRequest::Disable
    } else {
        rgit_core::UntrackedRequest::Config
    };
    let (split_config, untracked_config) = repo.index_extension_config()?;
    let mut stderr = crate::runner::Stderr;
    match (split, split_config) {
        (rgit_core::SplitRequest::Enable, Some(false)) => writeln!(
            stderr,
            "warning: core.splitIndex is set to false; remove or change it, if you really want to enable split index"
        )?,
        (rgit_core::SplitRequest::Disable, Some(true)) => writeln!(
            stderr,
            "warning: core.splitIndex is set to true; remove or change it, if you really want to disable split index"
        )?,
        _ => {}
    }
    match (untracked, untracked_config) {
        (rgit_core::UntrackedRequest::Enable, Some(false)) => writeln!(
            stderr,
            "warning: core.untrackedCache is set to false; remove or change it, if you really want to enable the untracked cache"
        )?,
        (rgit_core::UntrackedRequest::Disable, Some(true)) => writeln!(
            stderr,
            "warning: core.untrackedCache is set to true; remove or change it, if you really want to disable the untracked cache"
        )?,
        _ => {}
    }
    repo.update_index(
        &edits,
        UpdateIndexOptions {
            again,
            add: args.edit.add,
            remove: args.edit.remove,
            version: args.refresh.index_version,
            split,
            untracked,
        },
    )?;
    if args.refresh.verbose {
        for edit in edits {
            let (verb, path) = match edit {
                IndexEdit::Cache { path, .. } | IndexEdit::Worktree { path, .. } => ("add", path),
                IndexEdit::Remove(path) => ("remove", path),
                _ => continue,
            };
            write!(out, "{verb} '")?;
            out.write_all(path)?;
            writeln!(out, "'")?;
            if let Some(mode) = &args.flags.chmod {
                write!(out, "chmod {mode} '")?;
                out.write_all(path)?;
                writeln!(out, "'")?;
            }
        }
    }
    Ok(())
}

fn flag(set: bool, clear: bool) -> Option<bool> {
    (set || clear).then_some(set)
}

fn similarity(value: &str) -> std::result::Result<u8, String> {
    crate::rename_threshold(value).map_err(|error| error.to_string())
}

pub(crate) fn depth_limit(depth: i32, paths: &[Vec<u8>]) -> Result<Option<usize>> {
    if depth >= 0
        && rgit_core::pathspec::Pathspecs::new(paths)?
            .items()
            .iter()
            .any(|s| s.has_wildcards())
    {
        return Err("max-depth cannot be used with wildcard pathspecs".into());
    }
    Ok(usize::try_from(depth).ok())
}

fn diff_pairs(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    pair_args: &DiffPairsArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let args = &pair_args.output;
    let extra = &pair_args.extra;
    let status = &pair_args.status;
    use rgit_core::diff_plumbing::DiffEndpoint;
    if !args.summary.nul {
        diagnostic!("usage: working without -z is not supported");
        return Ok(129);
    }
    let mut input = crate::runner::stdin();
    let mut rows = Vec::new();
    let mut field = || -> Result<Option<Vec<u8>>> {
        let mut bytes = Vec::new();
        if (&mut input).take(65537).read_until(0, &mut bytes)? == 0 {
            return Ok(None);
        }
        if bytes.len() > 65536 {
            return Err("diff-pairs field limit".into());
        }
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        Ok(Some(bytes))
    };
    while let Some(header) = field()? {
        if header.is_empty() {
            continue;
        }
        let fields = header
            .strip_prefix(b":")
            .ok_or("expected raw diff record")?
            .split(|b| *b == b' ')
            .collect::<Vec<_>>();
        let [a, b, x, y, status] = fields.as_slice() else {
            return Err("invalid raw diff header".into());
        };
        let endpoint = |mode: &[u8], id: &[u8]| -> Result<Option<DiffEndpoint>> {
            let mode = u32::from_str_radix(std::str::from_utf8(mode)?, 8)?;
            if mode == 0o040000 {
                return Err("tree objects not supported".into());
            }
            let id = ObjectId::from_hex(id)?;
            if id.kind() != repo.object_hash() {
                return Err("incorrect object format".into());
            }
            Ok((mode != 0).then_some(DiffEndpoint { mode, id }))
        };
        let (&code, score) = status.split_first().ok_or("missing diff status")?;
        let similarity = if score.is_empty() {
            None
        } else {
            Some(std::str::from_utf8(score)?.parse()?)
        };
        let mut path = || -> Result<Vec<u8>> {
            field()?
                .filter(|p| !p.is_empty())
                .ok_or("got EOF while reading path".into())
        };
        let from = matches!(code, b'R' | b'C').then(&mut path).transpose()?;
        rows.push(RawDiff {
            old: endpoint(a, x)?,
            new: endpoint(b, y)?,
            path: path()?,
            from,
            status: code,
            similarity,
            stat: None,
        });
        if rows.len() > 1_000_000 {
            return Err("diff-pairs record limit".into());
        }
    }
    let changed = !rows.is_empty();
    if status.is_quiet() {
        return Ok(u8::from(changed));
    }
    if args.stats() || extra.shortstat {
        let diff = repo.pair_diff(
            &rows,
            rgit_core::log_show::HistoryDiff::Stat,
            Default::default(),
        )?;
        for (row, stat) in rows.iter_mut().zip(diff.stats) {
            row.stat = Some(stat);
        }
    }
    if extra.summary {
        crate::diff_cli::write_summary(out, &rows)?;
    }
    if extra.shortstat {
        let stats: Vec<_> = rows.iter().filter_map(|r| r.stat.clone()).collect();
        crate::pretty::shortstat(out, &stats)?;
    }
    if args.format.patch_toggle.no_patch {
        if args.summary.raw || args.summary.name_only || args.summary.name_status || args.stats() {
            print_diff_output(repo, rows, args, out)?;
        }
        return Ok(u8::from(status.exit_code && changed));
    }
    let only_summary_or_shortstat = (extra.summary || extra.shortstat)
        && !args.format.patch()
        && !args.summary.raw
        && !args.summary.name_only
        && !args.summary.name_status
        && !args.stats();
    if !only_summary_or_shortstat {
        if args.format.patch()
            || !(args.summary.raw
                || args.summary.name_only
                || args.summary.name_status
                || args.stats())
        {
            let color = args
                .format
                .color
                .mode(b"diff", directory, Some(repo), overrides)?
                .enabled();
            let content = rgit_core::diff_options::ContentDiff {
                auto_abbrev: args.format.abbrev.is_none()
                    && !args.format.no_abbrev
                    && !extra.full_index,
                abbreviation: if args.format.no_abbrev || extra.full_index {
                    None
                } else {
                    Some(args.format.abbrev.unwrap_or(7))
                },
                binary: extra.binary,
                prefixes: args.format.prefixes.resolve([b"a/", b"b/"])?,
                reverse_prefixes: false,
                indent_heuristic: (args.format.indent_heuristic || args.format.no_indent_heuristic)
                    .then_some(args.format.indent_heuristic),
                ..Default::default()
            };
            let patch = repo
                .pair_diff(&rows, rgit_core::log_show::HistoryDiff::Patch, content)?
                .patch;
            if color {
                crate::terminal::patch(out, &patch)?;
            } else {
                out.write_all(&patch)?;
            }
        } else {
            print_diff_output(repo, rows, args, out)?;
        }
    }
    Ok(u8::from(status.exit_code && changed))
}

fn render_pairs(
    repo: &Repository,
    rows: &[RawDiff],
    output: &DiffOutput,
    reverse: bool,
    stats: bool,
) -> Result<CommitDiff> {
    let content = rgit_core::diff_options::ContentDiff {
        auto_abbrev: output.format.abbrev.is_none(),
        abbreviation: Some(output.format.abbrev.unwrap_or(7)),
        prefixes: output.format.prefixes.resolve([b"a/", b"b/"])?,
        reverse_prefixes: reverse,
        indent_heuristic: (output.format.indent_heuristic || output.format.no_indent_heuristic)
            .then_some(output.format.indent_heuristic),
        ..Default::default()
    };
    use rgit_core::log_show::HistoryDiff;
    let style = if stats {
        HistoryDiff::StatPatch
    } else {
        HistoryDiff::Patch
    };
    Ok(repo.pair_diff(rows, style, content)?)
}

fn print_patch(
    repo: &Repository,
    source: rgit_core::DiffSource<'_>,
    paths: &[Vec<u8>],
    output: &DiffOutput,
    status: &DiffStatus,
    (renames, similarity): (Option<u8>, rgit_core::SimilarityOptions),
    out: &mut impl Write,
) -> Result<u8> {
    let filter = rgit_core::diff_options::DiffFilter::default();
    let request = rgit_core::DiffRequest {
        dirstat_changes: false,
        relative: b"",
        pickaxe: Default::default(),
        style: rgit_core::log_show::HistoryDiff::Patch,
        renames,
        similarity,
        filter: &filter,
        order: Default::default(),
        content: rgit_core::diff_options::ContentDiff {
            prefixes: output.format.prefixes.resolve([b"a/", b"b/"])?,
            auto_abbrev: output.format.abbrev.is_none(),
            abbreviation: Some(output.format.abbrev.unwrap_or(7)),
            indent_heuristic: (output.format.indent_heuristic || output.format.no_indent_heuristic)
                .then_some(output.format.indent_heuristic),
            ..Default::default()
        },
        raw: false,
        check: false,
        submodule: rgit_core::submodule::SubmoduleFormat::Short,
        ignore_submodules: None,
        whitespace: None,
        combined: Default::default(),
    };
    let report = repo.diff_report(source, paths, &request)?;
    if !status.is_quiet() {
        out.write_all(&report.diff.patch)?;
    }
    Ok(u8::from(
        (status.is_quiet() || status.exit_code) && report.different,
    ))
}

/// Combined name and patch output intersect all parents. Statistics include
/// every change from the first parent, even if another parent matches.
fn combined_output(
    repo: &Repository,
    rev: &rgit_core::BStr,
    parents: &[ObjectId],
    options: &TreeDiffOptions<'_>,
    output: &DiffOutput,
    (dense, filter): (bool, Option<&rgit_core::diff_options::DiffFilter>),
    show: Option<&crate::daily::ShowTargets>,
) -> Result<Option<Vec<u8>>> {
    use rgit_core::{BStr, diff_options::ContentDiff};
    let ids: Vec<_> = parents.iter().map(ToString::to_string).collect();
    let names: Vec<_> = ids.iter().map(|id| BStr::new(id.as_bytes())).collect();
    let summary = &output.summary;
    let mut listing = Vec::new();
    let out = &mut listing;
    let names_only = summary.name_only || summary.name_status;
    let patch = output.format.patch()
        || !output.format.patch_toggle.no_patch && dense && !output.stats() && !summary.raw;
    let select_commit = show.is_some() && !options.paths.is_empty();
    let rows = if !output.stats() || names_only || summary.raw || patch || select_commit {
        repo.combined_rows_with_options(rev, &names, options)?
    } else {
        Vec::new()
    };
    // A path selects the merge independently of which pairs are
    // displayed. Only recheck when the status filter hid every row.
    if select_commit
        && rows.is_empty()
        && (filter.is_none()
            || repo
                .combined_rows_with_options(
                    rev,
                    &names,
                    &TreeDiffOptions {
                        filter: None,
                        ..*options
                    },
                )?
                .is_empty())
    {
        return Ok(None);
    }
    if show.is_some_and(|targets| targets.no_patch) {
        return Ok(Some(listing));
    }
    if names_only || summary.raw || !patch && !output.stats() {
        let mut abbrev = output
            .format
            .abbrev
            .map(|len| repo.abbreviations(Some(len)))
            .transpose()?;
        let null = ObjectId::null(repo.object_hash());
        for row in &rows {
            if !names_only {
                out.extend(std::iter::repeat_n(b':', parents.len()));
                let entries = row.parents.iter().chain(std::iter::once(&row.result));
                for entry in entries.clone() {
                    write!(out, "{:06o} ", entry.as_ref().map_or(0, |e| e.mode))?;
                }
                for entry in entries {
                    let id = entry.as_ref().map_or(null, |e| e.id);
                    if let Some(abbrev) = &mut abbrev {
                        write!(out, "{} ", abbrev.diff_id(id)?)?;
                    } else {
                        write!(out, "{id} ")?;
                    }
                }
            }
            if !summary.name_only {
                out.extend(row.statuses());
                out.push(if summary.nul { 0 } else { b'\t' });
            }
            write_entry_path(out, row.path(), summary.nul, false)?;
        }
        if names_only {
            return Ok(Some(listing));
        }
    }
    if output.stats() {
        let stats = repo.combined_first_parent_stats(names[0], rev, options)?;
        let raw = std::mem::take(out);
        if summary.numstat {
            for stat in &stats {
                crate::pretty::numstat_counts(out, stat)?;
                numstat_path(out, stat.from.as_deref(), &stat.path, summary.nul)?;
            }
        }
        if show.is_some_and(|targets| targets.shortstat) {
            crate::pretty::shortstat(out, &stats)?;
        } else if summary.stat {
            crate::pretty::diff(
                out,
                &CommitDiff {
                    stats,

                    ..Default::default()
                },
            )?;
        }
        out.extend_from_slice(&raw);
    }
    if patch {
        let hunks = repo.combined_patch(
            &rows,
            dense,
            &ContentDiff {
                prefixes: output.format.prefixes.resolve([b"a/", b"b/"])?,
                auto_abbrev: true,
                ..Default::default()
            },
        )?;
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.extend_from_slice(&hunks);
    }
    Ok(Some(listing))
}

pub(crate) fn show_combined(
    repo: &Repository,
    entry: &rgit_core::log_show::HistoryEntry,
    paths: &[Vec<u8>],
    args: &crate::daily::Show,
    similarity: rgit_core::SimilarityOptions,
    filter: Option<&rgit_core::diff_options::DiffFilter>,
) -> Result<Option<Vec<u8>>> {
    let raw_only = args.raw() && args.extra_output();
    let output = DiffOutput {
        format: DiffFormat {
            abbrev: Some(args.pretty.abbrev().unwrap_or(7)),
            patch_toggle: crate::shared_args::PatchToggleArgs {
                patch: !raw_only
                    && (args.combined.patch
                        || !(args.stat()
                            || args.numstat()
                            || args.targets.shortstat
                            || args.raw())),
                no_patch: false,
            },
            ..Default::default()
        },
        summary: DiffSummary {
            raw: args.raw(),
            name_only: args.targets.name_only,
            name_status: args.targets.name_status,
            stat: !raw_only && (args.stat() || args.targets.shortstat),
            numstat: !raw_only && args.numstat(),
            ..Default::default()
        },
    };
    let rev = entry.id.to_string();
    let rev = rgit_core::BStr::new(rev.as_bytes());
    combined_output(
        repo,
        rev,
        &entry.display_parents,
        &TreeDiffOptions {
            paths,
            filter,
            recursive: true,
            renames: similarity.history_threshold(),
            similarity,
            ..Default::default()
        },
        &output,
        (!args.combined.full, filter),
        Some(&args.targets),
    )
}

fn diff_tree(
    repo: &Repository,
    directory: &Path,
    args: &DiffTreeArgs,
    similarity: rgit_core::SimilarityOptions,
    out: &mut impl Write,
) -> Result<u8> {
    let filter = args.mode.filter.parse()?;
    let paths = investigation::pathspecs(repo, directory, &args.input.paths)?;
    let options = TreeDiffOptions {
        filter: filter.as_ref(),
        max_depth: args
            .output
            .format
            .max_depth
            .map(|d| depth_limit(d, &paths))
            .transpose()?
            .flatten(),
        recursive: args.mode.recursive
            || args.input.cc
            || args.input.combined
            || args.input.show_trees
            || args.input.find_object.is_some()
            || args.output.format.max_depth.is_some()
            || args.output.format.patch()
            || args.mode.summary,
        // Patch rendering computes its own statistics from the same blobs.
        stats: (args.output.stats() || args.mode.shortstat)
            && (!args.output.format.patch()
                || args.mode.remerge_diff
                || args.input.cc
                || args.input.combined)
            && !args.status.is_quiet(),
        root: args.mode.root,
        // Quiet comparison tests the original add/delete pairs even with -M.
        renames: args.mode.rename.filter(|_| !args.status.is_quiet()),
        similarity: if args.status.is_quiet() {
            Default::default()
        } else {
            similarity
        },
        show_trees: args.input.show_trees || args.input.find_object.is_some(),
        find_object: args
            .input
            .find_object
            .as_deref()
            .map(|arg| -> Result<_> { Ok(repo.resolve(os_bytes(arg)?)?) })
            .transpose()?,
        paths: &paths,
    };
    let tree =
        |input: TreeDiffInput<'_>| -> Result<TreeDiff> { Ok(repo.diff_tree(input, &options)?) };
    if args.mode.remerge_diff && (args.mode.shortstat || args.mode.summary) {
        return Err("diff-tree --shortstat and --summary are unsupported for remerge diffs".into());
    }
    let effective_format: Option<&str> = args.input.format.as_deref().or_else(|| {
        (args.mode.verbose.is_verbose() && args.input.revisions.len() == 1).then_some("medium")
    });
    if args.input.combined || args.input.cc || effective_format.is_some() {
        let [commit] = args.input.revisions.as_slice() else {
            return Err("combined or formatted diff-tree requires one commit".into());
        };
        let rev = os_bytes(commit)?;
        let parents = repo.commit_parents(rev)?;
        let combined = (args.input.combined || args.input.cc) && parents.len() > 1;
        if combined && (args.mode.shortstat || args.mode.summary) {
            return Err(
                "diff-tree --shortstat and --summary are unsupported for combined merges".into(),
            );
        }
        let mut listing = Vec::new();
        let changed = if combined && args.status.is_quiet() {
            // The combined plumbing header survives --quiet, the records do not.
            false
        } else if combined {
            listing = combined_output(
                repo,
                rev,
                &parents,
                &options,
                &args.output,
                (args.input.cc, filter.as_ref()),
                None,
            )?
            .unwrap_or_default();
            !listing.is_empty()
        } else {
            let mut diff = tree(TreeDiffInput::Commit(rev))?;
            diff.header.clear();
            print_tree(repo, diff, args, &mut listing)?
        };
        if combined || changed && !args.status.is_quiet() {
            if !args.mode.no_commit_id {
                if let Some(template) = effective_format {
                    let pretty = crate::pretty::PrettyArgs::with_format(template.to_owned());
                    let fmt = pretty.format(repo, directory, &[], false)?;
                    let objects = repo.show_object(rev, rgit_core::log_show::HistoryDiff::None)?;
                    let mut header = Vec::new();
                    crate::pretty::objects(
                        &mut header,
                        &objects,
                        &fmt,
                        crate::pretty::StatFormat::Full,
                        &mut None,
                    )?;
                    if !header.is_empty() {
                        out.write_all(&header)?;
                        if template != "oneline" {
                            if args.output.summary.stat && args.output.format.patch() {
                                out.write_all(b"---\n")?;
                            } else {
                                out.write_all(b"\n")?;
                            }
                        }
                    }
                } else {
                    write!(out, "{}", repo.resolve(rev)?)?;
                    out.write_all(terminator(args.output.summary.nul))?;
                }
            }
            out.write_all(&listing)?;
        }
        // Git does not set the two-sided change bit for combined records.
        return Ok(u8::from(
            !combined && (args.status.is_quiet() || args.status.exit_code) && changed,
        ));
    }
    if args.mode.remerge_diff {
        let [commit] = args.input.revisions.as_slice() else {
            return Err("--remerge-diff requires one commit".into());
        };
        let id = repo.resolve(os_bytes(commit)?)?;
        use rgit_core::log_show::HistoryDiff;
        let style = match (
            args.output.format.patch() && !args.status.is_quiet(),
            options.stats,
        ) {
            (true, true) => HistoryDiff::StatPatch,
            (true, false) => HistoryDiff::Patch,
            (false, true) => HistoryDiff::Stat,
            (false, false) => HistoryDiff::None,
        };
        if let Some(report) = repo.remerge_diff(id, &paths, options.filter, style)? {
            let changed = !report.raw.is_empty();
            if changed && !args.status.is_quiet() {
                if !args.mode.no_commit_id {
                    writeln!(out, "{id}")?;
                }
                let summary = &args.output.summary;
                if !args.output.format.patch()
                    || options.stats
                    || summary.raw
                    || summary.name_only
                    || summary.name_status
                {
                    print_diff_output(repo, report.raw, &args.output, out)?;
                }
                out.write_all(&report.diff.patch)?;
            }
            return Ok(u8::from(
                (args.status.is_quiet() || args.status.exit_code) && changed,
            ));
        }
    }
    let base;
    let revisions = if args.mode.merge_base {
        let [a, b] = args.input.revisions.as_slice() else {
            return Err("--merge-base only works with two commits".into());
        };
        base = [
            OsString::from(crate::diff_cli::merge_base(
                repo,
                os_bytes(a)?,
                os_bytes(b)?,
            )?),
            b.clone(),
        ];
        &base[..]
    } else {
        args.input.revisions.as_slice()
    };
    let mut changed = match revisions {
        [old, new] => print_tree(
            repo,
            tree(if args.mode.reverse {
                TreeDiffInput::Trees(os_bytes(new)?, os_bytes(old)?)
            } else {
                TreeDiffInput::Trees(os_bytes(old)?, os_bytes(new)?)
            })?,
            args,
            out,
        )?,
        [commit] => print_tree(
            repo,
            tree(TreeDiffInput::Commit(os_bytes(commit)?))?,
            args,
            out,
        )?,
        [] => false,
        _ => return Err("diff-tree takes at most two revisions".into()),
    };
    if args.input.stdin {
        let mut input = crate::runner::stdin();
        let mut line = Vec::new();
        loop {
            line.clear();
            if (&mut input).take(65_537).read_until(b'\n', &mut line)? == 0 {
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
                .filter(|id| id.kind() == repo.object_hash());
            let Some(first) = first else {
                out.write_all(&line)?;
                out.flush()?;
                continue;
            };
            let ids = std::iter::once(Ok(first))
                .chain(words.map(ObjectId::from_hex))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            changed |= print_tree(repo, tree(TreeDiffInput::Stdin(&ids))?, args, out)?;
            out.flush()?;
        }
    }
    Ok(u8::from(
        (args.status.is_quiet() || args.status.exit_code) && changed,
    ))
}

fn print_tree(
    repo: &Repository,
    diff: TreeDiff,
    args: &DiffTreeArgs,
    out: &mut impl Write,
) -> Result<bool> {
    let explicit_trees = diff.header.len() == 2;
    if explicit_trees || !args.mode.no_commit_id && !diff.rows.is_empty() && !diff.header.is_empty()
    {
        for (i, id) in diff.header.iter().enumerate() {
            if i != 0 {
                out.write_all(b" ")?;
            }
            write!(out, "{id}")?;
        }
        out.write_all(terminator(args.output.summary.nul && !explicit_trees))?;
    }
    let changed = !diff.rows.is_empty();
    if changed && !args.status.is_quiet() {
        let summary = &args.output.summary;
        if summary.name_only || summary.name_status {
            print_diff(repo, &diff.rows, &args.output, out)?;
            return Ok(changed);
        }
        let stats = args.output.stats() || args.mode.shortstat;
        let patch = args.output.format.patch()
            || !args.output.format.patch_toggle.no_patch
                && args.input.cc
                && !stats
                && !summary.raw
                && !args.mode.summary;
        if !patch && !args.mode.summary && !args.mode.shortstat {
            if args.output.format.patch_toggle.no_patch && !summary.raw && !stats {
                return Ok(changed);
            }
            print_diff_output(repo, diff.rows, &args.output, out)?;
            return Ok(changed);
        }
        let mut prefix = Vec::new();
        if summary.raw {
            print_diff(repo, &diff.rows, &args.output, &mut prefix)?;
        }
        let mut rendered = if patch {
            render_pairs(repo, &diff.rows, &args.output, args.mode.reverse, stats)?
        } else {
            CommitDiff {
                stats: diff
                    .rows
                    .iter()
                    .filter_map(|row| row.stat.clone())
                    .collect(),
                ..Default::default()
            }
        };
        let patch_bytes = std::mem::take(&mut rendered.patch);
        if summary.numstat {
            for stat in &rendered.stats {
                crate::pretty::numstat_counts(&mut prefix, stat)?;
                numstat_path(&mut prefix, stat.from.as_deref(), &stat.path, summary.nul)?;
            }
        }
        if summary.stat {
            crate::pretty::diff(&mut prefix, &rendered)?;
        }
        if args.mode.shortstat {
            crate::pretty::shortstat(&mut prefix, &rendered.stats)?;
        }
        if args.mode.summary {
            crate::diff_cli::write_summary(&mut prefix, &diff.rows)?;
        }
        if !prefix.is_empty() {
            out.write_all(&prefix)?;
            if !patch_bytes.is_empty() {
                out.write_all(terminator(summary.nul))?;
            }
        }
        out.write_all(&patch_bytes)?;
    }
    Ok(changed)
}

fn diff_status(
    repo: &Repository,
    rows: Vec<RawDiff>,
    output: &DiffOutput,
    status: &DiffStatus,
    out: &mut impl Write,
) -> Result<u8> {
    let changed = !rows.is_empty();
    if !status.is_quiet() {
        print_diff_output(repo, rows, output, out)?;
    }
    Ok(u8::from((status.is_quiet() || status.exit_code) && changed))
}

impl DiffOutput {
    fn stats(&self) -> bool {
        self.summary.numstat || self.summary.stat
    }
}

pub(crate) fn show_pairs(
    repo: &Repository,
    entry: &rgit_core::log_show::HistoryEntry,
    args: &crate::daily::Show,
    paths: &[Vec<u8>],
    similarity: rgit_core::SimilarityOptions,
    filter: Option<&rgit_core::diff_options::DiffFilter>,
    out: &mut Vec<u8>,
) -> Result<()> {
    use rgit_core::log_show::HistoryDiff;
    let output = DiffOutput {
        format: DiffFormat {
            abbrev: Some(args.pretty.abbrev().unwrap_or(7)),
            ..Default::default()
        },
        summary: DiffSummary {
            raw: args.raw(),
            stat: args.stat(),
            numstat: args.numstat(),
            ..Default::default()
        },
    };
    if entry.display_parents.len() > 1 {
        return Ok(());
    }
    let base = entry
        .display_parents
        .first()
        .copied()
        .unwrap_or_else(|| ObjectId::empty_tree(repo.object_hash()));
    let style = match (output.stats(), args.binary() || args.combined.patch) {
        (true, true) => HistoryDiff::StatPatch,
        (true, false) => HistoryDiff::Stat,
        (false, true) => HistoryDiff::Patch,
        (false, false) => HistoryDiff::None,
    };
    let report = repo.diff_report(
        rgit_core::DiffSource::TreesById(base, entry.id),
        paths,
        &rgit_core::DiffRequest {
            relative: b"",
            pickaxe: Default::default(),
            style,
            renames: similarity.history_threshold(),
            similarity,
            content: rgit_core::diff_options::ContentDiff {
                binary: args.binary(),
                abbreviation: output.format.abbrev,
                auto_abbrev: args.pretty.abbrev().is_none(),
                ..Default::default()
            },
            filter: filter.unwrap_or(&Default::default()),
            order: Default::default(),
            raw: true,
            check: false,
            dirstat_changes: false,
            submodule: rgit_core::submodule::SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Default::default(),
        },
    )?;
    let rows = report.raw;
    if rows.is_empty() {
        return Ok(());
    }
    let patch = report.diff.patch;
    if !out.is_empty() {
        out.push(b'\n');
    }
    if output.summary.raw || output.stats() {
        let mut stats = output;
        if stats.summary.raw {
            crate::diff_cli::write_raw(
                out,
                &rows,
                (repo.object_hash(), args.pretty.abbrev()),
                Some(repo),
                true,
                false,
                false,
            )?;
            stats.summary.raw = false;
        }
        if stats.stats() {
            print_diff_output(repo, rows, &stats, out)?;
        }
        if !patch.is_empty() {
            out.push(b'\n');
        }
    }
    out.extend_from_slice(&patch);
    Ok(())
}

fn numstat_path(out: &mut impl Write, from: Option<&[u8]>, path: &[u8], nul: bool) -> Result<()> {
    if nul {
        if let Some(from) = from {
            out.write_all(b"\0")?;
            write_entry_path(out, from, true, false)?;
        }
        write_entry_path(out, path, true, false)?;
    } else {
        crate::pretty::stat_path(out, from, path)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn print_diff_output(
    repo: &Repository,
    rows: Vec<RawDiff>,
    output: &DiffOutput,
    out: &mut impl Write,
) -> Result<()> {
    if (!output.stats() && !output.format.patch_toggle.no_patch)
        || output.summary.raw
        || output.summary.name_only
        || output.summary.name_status
    {
        print_diff(repo, &rows, output, out)?;
    }
    if output.summary.numstat {
        for row in &rows {
            let stat = row.stat.as_ref().ok_or("missing diff statistics")?;
            if stat.binary_sizes.is_some() {
                out.write_all(b"-\t-\t")?;
            } else {
                write!(out, "{}\t{}\t", stat.insertions, stat.deletions)?;
            }
            numstat_path(out, row.from.as_deref(), &row.path, output.summary.nul)?;
        }
    }
    if output.summary.stat {
        let stats = rows.into_iter().filter_map(|row| row.stat).collect();
        crate::pretty::diff(
            out,
            &CommitDiff {
                stats,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

fn print_diff(
    repo: &Repository,
    rows: &[RawDiff],
    output: &DiffOutput,
    out: &mut impl Write,
) -> Result<()> {
    let hash = repo.object_hash();
    let null = ObjectId::null(hash);
    let mut ids = output
        .format
        .abbrev
        .map(|len| repo.abbreviations(Some(len)))
        .transpose()?;
    for row in rows {
        if !output.summary.name_only {
            if !output.summary.name_status {
                let (old_mode, old_id) = row
                    .old
                    .map_or((0, null), |version| (version.mode, version.id));
                let (new_mode, new_id) = row
                    .new
                    .map_or((0, null), |version| (version.mode, version.id));
                let mut id = |oid: ObjectId| -> Result<String> {
                    if let Some(ids) = &mut ids {
                        Ok(ids.diff_id(oid)?)
                    } else {
                        Ok(oid.to_string())
                    }
                };
                write!(
                    out,
                    ":{old_mode:06o} {new_mode:06o} {} {} ",
                    id(old_id)?,
                    id(new_id)?
                )?;
            }
            write!(out, "{}", char::from(row.status))?;
            if let Some(similarity) = row.similarity {
                write!(out, "{similarity:03}")?;
            }
            out.write_all(if output.summary.nul { b"\0" } else { b"\t" })?;
            if let Some(from) = &row.from {
                if output.summary.nul {
                    write_entry_path(out, from, true, false)?;
                } else {
                    crate::write_quoted_path(out, from, false, false)?;
                    out.write_all(b"\t")?;
                }
            }
        }
        write_entry_path(out, &row.path, output.summary.nul, false)?;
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
            diagnostic!("fatal: '{}' is not a valid branch name", raw);
            return Ok(128);
        };
        out.write_all(&name)?;
        out.write_all(b"\n")?;
        return Ok(0);
    }

    let raw_bytes: &[u8] = raw.as_ref();
    if raw_bytes.starts_with(b"-") {
        diagnostic!(
            "usage: rgit check-ref-format [--normalize] [--allow-onelevel] [--refspec-pattern] <refname>"
        );
        return Ok(129);
    }
    let Some(name) = ref_name(
        raw_bytes,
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
