use std::{ffi::OsString, io::Write, path::Path};

use clap::{Args, Subcommand};
use rgit_core::{
    Repository,
    history_filter::LineTrace,
    log_show::{Decorate, HistoryDiff, HistoryOptions},
    signing::{Signing, gpg},
    write::{LocalRepository, StashFiles},
};

use crate::{
    Command, Result, edited_message, external_git,
    history_cli::{FilterArgs, GraphArgs, HistoryCommand, ParentArgs, WalkArgs},
    identity, os_bytes, pretty, repo_relative, signing_cli, stripspace, worktree_prefix,
};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum DailyCommand {
    /// Display a commit, tag, tree or blob.
    Show(Box<Show>),
    /// List, create or delete tags.
    Tag(Box<Tag>),
    /// Restore selected paths in the index or worktree.
    Restore(Box<Restore>),
    /// Remove tracked paths.
    Rm(Box<Rm>),
    /// Move a tracked file or directory.
    Mv(Box<Mv>),
    /// Save or restore staged and working changes.
    Stash(Box<Stash>),
    /// Manage repository remotes.
    Remote(Box<Remote>),
    /// Read or edit repository-local configuration.
    Config(Box<crate::config_cli::Config>),
}

/// `log` decoration flags. Kept out of `Log` so clap's generated builder
/// frame for `log` stays within the 256 KiB parser stack budget on x86_64
/// debug builds.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct DecorationArgs {
    #[arg(long, conflicts_with = "no_decorate", num_args = 0..=1, require_equals = true, default_missing_value = "short", value_parser = ["short", "full", "no"])]
    decorate: Option<String>,
    #[arg(long)]
    no_decorate: bool,
    #[arg(long, value_name = "PATTERN")]
    decorate_refs: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    decorate_refs_exclude: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct LogOptions {
    #[arg(long)]
    ignore_missing: bool,
    #[arg(long, overrides_with = "abbrev")]
    no_abbrev: bool,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(long, conflicts_with_all=["name_only","name_status","no_patch","stat"])]
    numstat: bool,
    #[arg(long, conflicts_with_all=["name_only","name_status","no_patch","remerge_diff","follow","line_trace","pickaxe","pickaxe_lines","find_object","stat","numstat","dirstat"])]
    raw: bool,
    #[arg(long, overrides_with_all = ["date_order", "author_date_order"])]
    topo_order: bool,
    #[arg(long, overrides_with_all = ["topo_order", "author_date_order"])]
    date_order: bool,
    #[arg(long, overrides_with_all = ["topo_order", "date_order"])]
    author_date_order: bool,
}

// Keep these builders alongside PrettyArgs and WalkArgs. Generating these
// flags in Log itself overflows the 256 KiB x86_64 debug parser stack.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct LogSearch {
    #[arg(short = 'S', conflicts_with = "pickaxe_lines")]
    pickaxe: Option<OsString>,
    #[arg(short = 'G')]
    pickaxe_lines: Option<OsString>,
    #[arg(long, conflicts_with_all=["pickaxe","pickaxe_lines","pickaxe_all"])]
    find_object: Option<OsString>,
    #[arg(long, requires = "pickaxe")]
    pickaxe_regex: bool,
    #[arg(short = 'L', value_name = "START,END:FILE|:FUNCTION:FILE")]
    line_trace: Option<OsString>,
    #[arg(long)]
    pickaxe_all: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct LogSearchDisplay {
    #[arg(short = 't')]
    show_trees: bool,
    #[arg(long)]
    children: bool,
    #[arg(long = "parents", conflicts_with = "children")]
    show_parents: bool,
    #[arg(long, conflicts_with = "remerge_diff", overrides_with_all = ["split_merges", "full_combined"])]
    cc: bool,
    #[arg(short = 'c', conflicts_with = "remerge_diff", overrides_with_all = ["split_merges", "cc"])]
    full_combined: bool,
    #[arg(short = 'm', conflicts_with = "remerge_diff", overrides_with_all = ["full_combined", "cc"])]
    split_merges: bool,
    #[arg(long,num_args=0..=1,require_equals=true,default_missing_value="default",overrides_with="no_color_moved")]
    color_moved: Option<String>,
    #[arg(long, overrides_with = "color_moved")]
    no_color_moved: bool,
    #[arg(long)]
    follow: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct LogDiffMode {
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="", value_name="PARAMS", overrides_with="no_patch")]
    dirstat: Option<String>,
    #[arg(long)]
    remerge_diff: bool,
    #[arg(short = 'g', long)]
    walk_reflogs: bool,
    #[arg(long)]
    show_signature: bool,
    #[arg(long, conflicts_with_all=["no_patch","name_only","name_status"])]
    stat: bool,
    #[arg(short = 'p', long, group = "log_diff")]
    patch: bool,
    #[arg(short = 's', long, group = "log_diff")]
    no_patch: bool,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(long, group = "log_diff")]
    name_only: bool,
    #[arg(long, group = "log_diff")]
    name_status: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct LogTargets {
    #[command(flatten)]
    filter: crate::diff_cli::DiffFilterArgs,
    /// Use the default rename detection threshold.
    #[arg(short = 'M', long)]
    find_renames: bool,
    #[arg(long)]
    graph: bool,
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[command(mut_arg("abbrev", |arg| arg.default_value_if("no_abbrev", "true", "64")))]
pub struct Log {
    #[command(flatten)]
    mode: LogDiffMode,
    #[command(flatten)]
    walk: WalkArgs,
    #[command(flatten)]
    selection: GraphArgs,
    #[command(flatten)]
    parents: ParentArgs,
    #[command(flatten)]
    filters: Box<FilterArgs>,
    #[command(flatten)]
    pretty: pretty::PrettyArgs,
    #[command(flatten)]
    notes: pretty::NotesArgs,
    #[command(flatten)]
    order: LogOptions,
    #[command(flatten)]
    similarity: crate::diff_cli::SimilarityArgs,
    #[command(flatten)]
    search: Box<LogSearch>,
    #[command(flatten)]
    search_display: Box<LogSearchDisplay>,
    #[command(flatten)]
    decoration: DecorationArgs,
    #[arg(skip)]
    pub(crate) path_separator: bool,
    #[command(flatten)]
    targets: LogTargets,
}

impl Log {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(Self, bool)> {
        let mut args = Self::default();
        let mut separator = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            if separator {
                args.targets.paths.push(arg.clone());
                continue;
            }
            let s = arg.to_str()?;
            if s == "--" {
                separator = true;
                continue;
            }
            if s.is_empty() || s == "-" {
                return None;
            }
            if !s.starts_with('-') {
                args.targets.revisions.push(arg.clone());
                continue;
            }
            if args.pretty.fast_parse_color(s) {
                continue;
            }
            if let Some(n) = s
                .strip_prefix("--max-count=")
                .or_else(|| s.strip_prefix("-n"))
                .or_else(|| {
                    s.strip_prefix('-')
                        .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
                })
                && !n.is_empty()
            {
                args.walk.limits.max_count = Some(n.parse().ok()?);
                continue;
            }
            if let Some(n) = s.strip_prefix("--skip=") {
                args.walk.limits.skip = n.parse().ok()?;
                continue;
            }
            if let Some(fmt) = s
                .strip_prefix("--format=")
                .or_else(|| s.strip_prefix("--pretty="))
            {
                args.pretty.push_format(fmt.to_owned());
                continue;
            }
            match s {
                "--ignore-missing" if !args.order.ignore_missing => {
                    args.order.ignore_missing = true;
                }
                "--no-renames" if !args.order.no_renames => args.order.no_renames = true,
                "--no-abbrev" if !args.order.no_abbrev => {
                    // Match Log's conditional Clap default without building
                    // the full command tree or resetting earlier format flags.
                    use clap::FromArgMatches;
                    let matches =
                        pretty::PrettyArgs::augment_args_for_update(crate::ClapCommand::new("log"))
                            .try_get_matches_from(["log", "--abbrev=64"])
                            .ok()?;
                    args.pretty.update_from_arg_matches(&matches).ok()?;
                    args.order.no_abbrev = true;
                }
                "-n" | "--max-count" => {
                    let val = iter.next()?.to_str()?;
                    args.walk.limits.max_count = Some(val.parse().ok()?);
                }
                "--skip" => {
                    let val = iter.next()?.to_str()?;
                    args.walk.limits.skip = val.parse().ok()?;
                }
                "--oneline" => {
                    if args.pretty.is_oneline() {
                        return None;
                    }
                    args.pretty.set_oneline();
                }
                "--format" | "--pretty" => {
                    args.pretty.push_format("medium".to_owned());
                }
                "--first-parent" => {
                    if args.walk.first_parent {
                        return None;
                    }
                    args.walk.first_parent = true;
                }
                "--merges" => {
                    if args.walk.merges {
                        return None;
                    }
                    args.walk.merges = true;
                }
                "--no-merges" => {
                    if args.walk.no_merges {
                        return None;
                    }
                    args.walk.no_merges = true;
                }
                "--reverse" => {
                    if args.walk.reverse {
                        return None;
                    }
                    args.walk.reverse = true;
                }
                "--all" => {
                    if args.walk.all {
                        return None;
                    }
                    args.walk.all = true;
                }
                "--branches" => {
                    if args.walk.branches {
                        return None;
                    }
                    args.walk.branches = true;
                }
                "--tags" => {
                    if args.walk.tags {
                        return None;
                    }
                    args.walk.tags = true;
                }
                "--remotes" => {
                    if args.walk.remotes {
                        return None;
                    }
                    args.walk.remotes = true;
                }
                "--stat" => {
                    if args.mode.stat
                        || args.mode.no_patch
                        || args.mode.name_only
                        || args.mode.name_status
                        || args.order.raw
                        || args.order.numstat
                    {
                        return None;
                    }
                    args.mode.stat = true;
                }
                "--raw" => {
                    if args.order.raw
                        || args.mode.stat
                        || args.order.numstat
                        || args.mode.no_patch
                        || args.mode.name_only
                        || args.mode.name_status
                        || args.search_display.follow
                    {
                        return None;
                    }
                    args.order.raw = true;
                }
                "--numstat" => {
                    if args.order.numstat
                        || args.mode.stat
                        || args.order.raw
                        || args.mode.no_patch
                        || args.mode.name_only
                        || args.mode.name_status
                    {
                        return None;
                    }
                    args.order.numstat = true;
                }
                "-p" | "--patch" => {
                    if args.mode.patch
                        || args.mode.no_patch
                        || args.mode.name_only
                        || args.mode.name_status
                    {
                        return None;
                    }
                    args.mode.patch = true;
                }
                "-s" | "--no-patch" => {
                    if args.mode.no_patch
                        || args.mode.patch
                        || args.mode.name_only
                        || args.mode.name_status
                        || args.mode.stat
                        || args.order.raw
                        || args.order.numstat
                    {
                        return None;
                    }
                    args.mode.no_patch = true;
                }
                "--name-only" => {
                    if args.mode.name_only
                        || args.mode.patch
                        || args.mode.no_patch
                        || args.mode.name_status
                        || args.mode.stat
                        || args.order.raw
                        || args.order.numstat
                    {
                        return None;
                    }
                    args.mode.name_only = true;
                }
                "--name-status" => {
                    if args.mode.name_status
                        || args.mode.patch
                        || args.mode.no_patch
                        || args.mode.name_only
                        || args.mode.stat
                        || args.order.raw
                        || args.order.numstat
                    {
                        return None;
                    }
                    args.mode.name_status = true;
                }
                "-c" => {
                    if args.search_display.full_combined {
                        return None;
                    }
                    args.search_display.full_combined = true;
                    args.search_display.cc = false;
                    args.search_display.split_merges = false;
                }
                "--cc" => {
                    if args.search_display.cc {
                        return None;
                    }
                    args.search_display.cc = true;
                    args.search_display.full_combined = false;
                    args.search_display.split_merges = false;
                }
                "-m" => {
                    if args.search_display.split_merges {
                        return None;
                    }
                    args.search_display.split_merges = true;
                    args.search_display.full_combined = false;
                    args.search_display.cc = false;
                }
                "--follow" => {
                    if args.search_display.follow || args.order.raw {
                        return None;
                    }
                    args.search_display.follow = true;
                }
                "--topo-order" => {
                    if args.order.topo_order {
                        return None;
                    }
                    args.order.topo_order = true;
                    args.order.date_order = false;
                    args.order.author_date_order = false;
                }
                "--date-order" => {
                    if args.order.date_order {
                        return None;
                    }
                    args.order.date_order = true;
                    args.order.topo_order = false;
                    args.order.author_date_order = false;
                }
                "--author-date-order" => {
                    if args.order.author_date_order {
                        return None;
                    }
                    args.order.author_date_order = true;
                    args.order.topo_order = false;
                    args.order.date_order = false;
                }
                "--graph" => {
                    if args.targets.graph {
                        return None;
                    }
                    args.targets.graph = true;
                }
                _ => return None,
            }
        }
        Some((args, separator))
    }

    /// Keep raw records with their commit so the normal log printer owns
    /// graph lanes, templates and separators, including empty merge diffs.
    fn raw_history(
        &self,
        repo: &Repository,
        history: &mut [rgit_core::log_show::HistoryEntry],
        selection: &rgit_core::log_show::ShowDiff<'_>,
        first_parent: bool,
        combined_ctx: Option<rgit_core::combined_diff::CombinedContext>,
    ) -> Result<()> {
        use rgit_core::{ObjectId, combined_diff::CombinedHistory};
        let mut combined = match combined_ctx {
            Some(ctx) => CombinedHistory::with_context(repo, ctx),
            None => CombinedHistory::new(repo),
        };
        let full_hex = self.order.no_abbrev
            || self
                .pretty
                .abbrev()
                .is_some_and(|n| n >= repo.object_hash().byte_len() * 2);
        let mut ids = (!full_hex)
            .then(|| repo.abbreviations(self.pretty.abbrev()))
            .transpose()?;
        let null = ObjectId::null(repo.object_hash());
        // Batch all two-parent merges across each 4,096-commit page in one
        // batched pass so interspersed octopus merges never split the worker
        // pool or force repeated commit-graph / pack-catalog setup.
        let use_combined = self.search_display.cc || self.search_display.full_combined;
        for page in history.chunks_mut(4096) {
            let mut pairs = if use_combined {
                let two_parent: Vec<usize> = page
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.display_parents.len() == 2)
                    .map(|(idx, _)| idx)
                    .collect();
                combined
                    .pairs_indexed(page, &two_parent, selection)?
                    .unwrap_or_default()
                    .into_iter()
            } else {
                Vec::new().into_iter()
            };
            for entry in page {
                let merge = entry.display_parents.len() > 1;
                let mut raw = Vec::new();
                if merge && use_combined {
                    let rows = if entry.display_parents.len() == 2 {
                        match pairs.next() {
                            Some(rows) => rows,
                            None => combined.rows(entry, selection)?,
                        }
                    } else {
                        combined.rows(entry, selection)?
                    };
                    entry.diff.combined = Some(Vec::new());
                    raw.reserve(rows.len() * 192);
                    for row in rows {
                        raw.extend(std::iter::repeat_n(b':', entry.display_parents.len()));
                        let versions = row.parents.iter().chain([&row.result]);
                        for version in versions.clone() {
                            let mode = version.as_ref().map_or(0, |v| v.mode);
                            let buf = [
                                b'0' + ((mode >> 15) & 7) as u8,
                                b'0' + ((mode >> 12) & 7) as u8,
                                b'0' + ((mode >> 9) & 7) as u8,
                                b'0' + ((mode >> 6) & 7) as u8,
                                b'0' + ((mode >> 3) & 7) as u8,
                                b'0' + (mode & 7) as u8,
                                b' ',
                            ];
                            raw.extend_from_slice(&buf);
                        }
                        for version in versions {
                            let id = version.as_ref().map_or(null, |v| v.id);
                            if let Some(ids) = ids.as_mut() {
                                write!(raw, "{} ", ids.diff_id(id)?)?;
                            } else {
                                const HEX: &[u8; 16] = b"0123456789abcdef";
                                for &byte in id.as_bytes() {
                                    raw.push(HEX[(byte >> 4) as usize]);
                                    raw.push(HEX[(byte & 0x0f) as usize]);
                                }
                                raw.push(b' ');
                            }
                        }
                        raw.extend(row.statuses());
                        raw.push(b'\t');
                        crate::write_entry_path(&mut raw, row.path(), false, false)?;
                    }
                } else if !merge || first_parent || self.search_display.split_merges {
                    let reports = repo.show_diff_sections(
                        entry,
                        selection,
                        first_parent || !merge,
                        Default::default(),
                        true,
                    )?;
                    for report in reports {
                        if report.diff.from_parent == entry.diff.from_parent {
                            crate::diff_cli::write_raw(
                                &mut raw,
                                &report.raw,
                                (repo.object_hash(), self.pretty.abbrev()),
                                Some(repo),
                                true,
                                false,
                                false,
                            )?;
                        }
                    }
                }
                entry.files.clear();
                if !entry.diff.patch.is_empty() && !raw.is_empty() {
                    raw.push(b'\n');
                }
                raw.append(&mut entry.diff.patch);
                entry.diff.patch = raw;
            }
        }
        Ok(())
    }
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct ShowDiffMode {
    #[arg(long, overrides_with_all = ["full", "cc"])]
    remerge_diff: bool,
    #[arg(long)]
    binary: bool,
    #[arg(long)]
    raw: bool,
    #[arg(long)]
    show_signature: bool,
    #[arg(long)]
    stat: bool,
    #[arg(long)]
    numstat: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct ShowPresentation {
    /// Compare a merge separately with each parent.
    #[arg(short = 'm')]
    split_merges: bool,
    #[arg(long)]
    first_parent: bool,
    #[arg(long)]
    summary: bool,
    #[arg(long)]
    compact_summary: bool,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="")]
    dirstat: Vec<String>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct ShowCombined {
    #[command(flatten)]
    filter: crate::diff_cli::DiffFilterArgs,
    /// Use the default rename detection threshold.
    #[arg(short = 'M', long)]
    find_renames: bool,
    #[arg(short = 'c', overrides_with_all = ["cc", "remerge_diff"])]
    pub(crate) full: bool,
    #[arg(long, overrides_with_all = ["full", "remerge_diff"])]
    pub(crate) cc: bool,
    #[arg(short = 'p', long)]
    pub(crate) patch: bool,
    #[arg(long)]
    no_commit_id: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct ShowTargets {
    #[arg(long)]
    pub(crate) shortstat: bool,
    #[arg(long, group = "show_diff")]
    pub(crate) name_only: bool,
    #[arg(long, group = "show_diff")]
    pub(crate) name_status: bool,
    #[arg(short = 's', long)]
    pub(crate) no_patch: bool,
    #[command(flatten)]
    pub(crate) quiet: crate::shared_args::QuietArg,
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[command(args_override_self = true)]
pub struct Show {
    #[arg(skip)]
    separated_template: bool,
    #[arg(skip)]
    pub(crate) path_separator: bool,
    #[command(flatten)]
    limits: crate::history_cli::WalkLimits,
    #[command(flatten)]
    filters: Box<FilterArgs>,
    #[command(flatten)]
    presentation: ShowPresentation,
    #[command(flatten)]
    mode: ShowDiffMode,
    #[command(flatten)]
    pub(crate) pretty: pretty::PrettyArgs,
    #[command(flatten)]
    notes: pretty::NotesArgs,
    #[command(flatten)]
    pub(crate) similarity: crate::diff_cli::SimilarityArgs,
    #[command(flatten)]
    pub(crate) targets: ShowTargets,
    #[command(flatten)]
    pub(crate) combined: ShowCombined,
}

pub(crate) struct ShowOrder {
    separated_template: bool,
    split_last: bool,
    cleared: Vec<&'static str>,
    skip_dirs: usize,
    pub(crate) no_patch: bool,
}

impl ShowOrder {
    pub(crate) fn from_matches(args: &clap::ArgMatches) -> Self {
        // Keep the position of -s/-q even when a later -p turns patches
        // back on. All earlier selectors remain cleared.
        let cut_no_patch = args
            .get_flag("no_patch")
            .then(|| args.index_of("no_patch"))
            .flatten();
        let cut_quiet = (args.get_flag("quiet") && !args.get_flag("no_quiet"))
            .then(|| args.index_of("quiet"))
            .flatten();
        let cut = match (cut_no_patch, cut_quiet) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let mut no_patch = cut.is_some();
        let mut cleared = Vec::new();
        for name in [
            "patch",
            "binary",
            "stat",
            "shortstat",
            "numstat",
            "raw",
            "summary",
            "compact_summary",
            "name_only",
            "name_status",
        ] {
            if args.get_flag(name) {
                if args.index_of(name) < cut {
                    cleared.push(name);
                } else if !matches!(name, "name_only" | "name_status") {
                    no_patch = false;
                }
            }
        }
        let mut skip_dirs = 0;
        for idx in args.indices_of("dirstat").into_iter().flatten() {
            if Some(idx) < cut {
                skip_dirs += 1;
            } else {
                no_patch = false;
            }
        }
        // Even when a later -c, --cc or --remerge-diff changes the output,
        // -m still selects commits by changes against any walked parent.
        Self {
            cleared,
            no_patch,
            skip_dirs,
            separated_template: args
                .get_many::<String>("format")
                .and_then(|mut values| values.next_back())
                .is_some_and(|spec| spec.starts_with("format:")),
            split_last: args.get_flag("split_merges")
                && ["full", "cc", "remerge_diff"].iter().all(|name| {
                    !args.get_flag(name) || args.index_of(name) < args.index_of("split_merges")
                }),
        }
    }
}

impl Show {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(Self, bool)> {
        let mut args = Self::default();
        let mut separator = false;
        let mut seen_no_patch = false;
        let mut seen_diff_output = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            if separator {
                args.targets.paths.push(arg.clone());
                continue;
            }
            let s = arg.to_str()?;
            if s == "--" {
                separator = true;
                continue;
            }
            if s.is_empty() || s == "-" {
                return None;
            }
            if !s.starts_with('-') {
                args.targets.revisions.push(arg.clone());
                continue;
            }
            if args.pretty.fast_parse_color(s) {
                continue;
            }
            if let Some(n) = s
                .strip_prefix("--max-count=")
                .or_else(|| s.strip_prefix("-n"))
                && !n.is_empty()
            {
                args.limits.max_count = Some(n.parse().ok()?);
                continue;
            }
            if let Some(fmt) = s
                .strip_prefix("--format=")
                .or_else(|| s.strip_prefix("--pretty="))
            {
                args.pretty.push_format(fmt.to_owned());
                continue;
            }
            match s {
                "-n" | "--max-count" => {
                    let val = iter.next()?.to_str()?;
                    args.limits.max_count = Some(val.parse().ok()?);
                }
                "--oneline" => {
                    args.pretty.set_oneline();
                }
                "--format" | "--pretty" => {
                    args.pretty.push_format("medium".to_owned());
                }
                "--stat" => {
                    seen_diff_output = true;
                    args.mode.stat = true;
                }
                "--numstat" => {
                    seen_diff_output = true;
                    args.mode.numstat = true;
                }
                "--raw" => {
                    seen_diff_output = true;
                    args.mode.raw = true;
                }
                "-p" | "--patch" => {
                    seen_diff_output = true;
                    args.combined.patch = true;
                }
                "--cc" => {
                    args.combined.cc = true;
                    args.combined.full = false;
                    args.mode.remerge_diff = false;
                }
                "-c" => {
                    args.combined.full = true;
                    args.combined.cc = false;
                    args.mode.remerge_diff = false;
                }
                "-s" | "--no-patch" => {
                    seen_no_patch = true;
                    args.targets.no_patch = true;
                }
                "--first-parent" => {
                    args.presentation.first_parent = true;
                }
                "--no-commit-id" => {
                    args.combined.no_commit_id = true;
                }
                _ => return None,
            }
        }
        // Let Clap's ShowOrder handle mixed `-s` + diff-output flag ordering/conflicts.
        if seen_no_patch && seen_diff_output {
            return None;
        }
        args.separated_template = args.pretty.last_format_is_separated_template();
        Some((args, separator))
    }

    /// Ordinary show preserves the operand order and can display non-commits.
    /// A range or explicit count switches to the same history walk as log.
    fn walked_commits(
        &self,
        repo: &Repository,
        revisions: &[OsString],
        selection: &rgit_core::log_show::ShowDiff<'_>,
        separate: bool,
        mailmap: &rgit_core::mailmap::Mailmap,
    ) -> Result<
        Option<(
            Vec<rgit_core::log_show::HistoryEntry>,
            rgit_core::RenameWarning,
        )>,
    > {
        use rgit_core::{log_show::MergeDiff, rev_list::RevListOptions};
        let roots = revisions
            .iter()
            .map(|r| os_bytes(r))
            .collect::<Result<Vec<_>>>()?;
        if self.limits.max_count.is_none()
            && !roots.iter().any(|r| rgit_core::rev_list::is_range(r))
        {
            return Ok(None);
        }
        let options = HistoryOptions {
            walk: RevListOptions {
                first_parent: self.presentation.first_parent,
                read_grafts: true,
                skip: self.limits.skip(),
                max_count: self.limits.max_count(),
                ..Default::default()
            },
            filters: self.filters.options()?,
            paths: selection.paths,
            diff: if separate {
                HistoryDiff::None
            } else {
                selection.style
            },
            similarity: selection.similarity,
            graph: false,
            show_pulls: false,
            find_object: None,
            show_trees: false,
            pickaxe: None,
            pickaxe_regex: false,
            pickaxe_lines: None,
            line_trace: None,
            pickaxe_all: false,
            follow: false,
            decorate: Decorate::No,
            abbreviation: self.pretty.abbrev(),
        };
        Ok(Some(repo.history_diff_report(
            &roots,
            options,
            Some(mailmap),
            selection.filter,
            MergeDiff::Show,
        )?))
    }

    pub(crate) fn apply_order(&mut self, order: ShowOrder) {
        self.separated_template = order.separated_template;
        self.targets.no_patch = order.no_patch;
        self.presentation.dirstat.drain(..order.skip_dirs);
        self.mode.binary &= !order.cleared.contains(&"binary");
        self.mode.raw &= !order.cleared.contains(&"raw");
        self.mode.stat &= !order.cleared.contains(&"stat");
        self.mode.numstat &= !order.cleared.contains(&"numstat");
        self.combined.patch &= !order.cleared.contains(&"patch");
        self.targets.shortstat &= !order.cleared.contains(&"shortstat");
        self.targets.name_only &= !order.cleared.contains(&"name_only");
        self.targets.name_status &= !order.cleared.contains(&"name_status");
        self.presentation.summary &= !order.cleared.contains(&"summary");
        self.presentation.compact_summary &= !order.cleared.contains(&"compact_summary");
        if order.split_last {
            self.combined.full = false;
            self.combined.cc = false;
            self.mode.remerge_diff = false;
        }
    }

    pub(crate) fn binary(&self) -> bool {
        self.mode.binary
    }

    pub(crate) fn raw(&self) -> bool {
        self.mode.raw
    }

    pub(crate) fn stat(&self) -> bool {
        self.mode.stat || self.presentation.compact_summary
    }

    pub(crate) fn numstat(&self) -> bool {
        self.mode.numstat
    }

    fn stats(&self) -> pretty::StatFormat {
        if self.mode.numstat {
            pretty::StatFormat::Numstat
        } else if self.targets.shortstat {
            pretty::StatFormat::Short
        } else {
            pretty::StatFormat::Full
        }
    }

    pub(crate) fn extra_output(&self) -> bool {
        !self.presentation.dirstat.is_empty()
            || self.presentation.summary
            || self.presentation.compact_summary
            || self.multiple_stats()
    }

    fn multiple_stats(&self) -> bool {
        self.mode.numstat && (self.stat() || self.targets.shortstat)
            || self.stat() && self.targets.shortstat
    }

    fn style(&self, dirs: Option<&crate::diff_cli::Dirstat>) -> HistoryDiff {
        if self.targets.no_patch {
            return HistoryDiff::None;
        }
        if self.targets.name_only {
            return HistoryDiff::NameOnly;
        }
        if self.targets.name_status {
            return HistoryDiff::NameStatus;
        }
        let stat = self.stat() || self.targets.shortstat || self.mode.numstat;
        let patch = self.combined.patch
            || self.mode.binary
            || !(stat || self.mode.raw || self.presentation.summary || dirs.is_some());
        if let Some(dirs) = dirs {
            return HistoryDiff::Dirstat {
                mode: dirs.mode(),
                stat,
                patch,
            };
        }
        match (stat, patch) {
            (true, true) => HistoryDiff::StatPatch,
            (true, false) => HistoryDiff::Stat,
            (false, true) => HistoryDiff::Patch,
            (false, false) => HistoryDiff::None,
        }
    }

    fn write_sections(
        &self,
        repo: &Repository,
        entry: &mut rgit_core::log_show::HistoryEntry,
        selection: &rgit_core::log_show::ShowDiff<'_>,
        format: &pretty::Format<'_>,
        verifier: &mut Option<rgit_core::signing::Verifier<'_>>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let names = self.targets.name_status || self.targets.name_only;
        // Ordinary patches, stats and names use the same pretty printer as
        // log -m. Raw and compact rows need the full pair metadata.
        let merge = entry.display_parents.len() > 1;
        let combined = merge && (self.combined.full || self.combined.cc);
        let extended = !names
            && (self.mode.raw
                || self.presentation.summary
                || self.presentation.compact_summary
                || self.multiple_stats()
                || combined
                || self.mode.remerge_diff
                || self.separated_template && selection.style == HistoryDiff::Patch);
        let defer = self.combined.no_commit_id;
        let content = rgit_core::diff_options::ContentDiff {
            binary: self.mode.binary,
            abbreviation: Some(self.pretty.abbrev().unwrap_or(7)),
            auto_abbrev: self.pretty.abbrev().is_none(),
            ..Default::default()
        };
        let reports = if self.mode.remerge_diff && merge {
            let Some(report) = repo.remerge_diff_with_content(
                entry.id,
                selection.paths,
                selection.filter,
                selection.style,
                content,
            )?
            else {
                return Ok(());
            };
            if report.raw.is_empty()
                && (selection.filter.is_some()
                    || !selection.paths.is_empty() && !self.presentation.split_merges)
            {
                return Ok(());
            }
            vec![report]
        } else if combined {
            vec![repo.show_combined_summary(
                entry,
                selection,
                self.pretty.abbrev(),
                self.combined.full,
            )?]
        } else {
            repo.show_diff_sections(
                entry,
                selection,
                self.presentation.first_parent || !self.presentation.split_merges,
                content,
                extended,
            )?
        };
        if reports.is_empty() {
            return Ok(());
        }
        // Combined raw rows describe paths changed against every parent.
        // The summary still uses the first parent's ordinary pairs.
        let combined_raw = if combined && self.mode.raw && self.extra_output() {
            Some(
                crate::tree_plumbing_cli::show_combined(
                    repo,
                    entry,
                    selection.paths,
                    self,
                    selection.similarity,
                    selection.filter,
                )?
                .unwrap_or_default(),
            )
        } else {
            None
        };
        let mut print = |out: &mut Vec<u8>, entry: &rgit_core::log_show::HistoryEntry| {
            pretty::history(
                out,
                std::slice::from_ref(entry),
                format,
                false,
                self.stats(),
                verifier,
            )
        };
        for report in reports {
            if defer {
                self.write_report(out, repo, report, format, combined_raw.as_deref())?;
                continue;
            }
            if !out.is_empty() && (format.separates() || self.separated_template) {
                out.push(b'\n');
            }
            if !extended {
                entry.diff = report.diff;
                entry.name_status = self.targets.name_status;
                if names && !self.targets.no_patch {
                    entry.files = report.entries.into_iter().map(Into::into).collect();
                }
                print(out, entry)?;
                continue;
            }
            entry.diff.from_parent = report.diff.from_parent;
            let start = out.len();
            print(out, entry)?;
            if combined || !report.entries.is_empty() || !report.raw.is_empty() {
                if out.len() != start && (combined || !format.is_oneline()) {
                    if !combined && self.stat() && !report.diff.patch.is_empty() {
                        out.extend_from_slice(b"---\n");
                    } else {
                        out.push(b'\n');
                    }
                }
                self.write_report(out, repo, report, format, combined_raw.as_deref())?;
            }
        }
        if defer {
            print(out, entry)?;
        }
        Ok(())
    }

    fn write_report(
        &self,
        out: &mut Vec<u8>,
        repo: &Repository,
        mut report: rgit_core::DiffReport,
        format: &pretty::Format<'_>,
        combined_raw: Option<&[u8]>,
    ) -> Result<()> {
        if self.targets.no_patch {
            return Ok(());
        }
        if self.targets.name_only || self.targets.name_status {
            return crate::diff_cli::write_names(
                out,
                &report.entries,
                self.targets.name_status,
                false,
            );
        }
        let start = out.len();
        let patch = std::mem::take(&mut report.diff.patch);
        if self.mode.raw && combined_raw.is_none() {
            crate::diff_cli::write_raw(
                out,
                &report.raw,
                (repo.object_hash(), self.pretty.abbrev()),
                Some(repo),
                true,
                false,
                false,
            )?;
        }
        if self.mode.numstat {
            for row in &report.diff.stats {
                pretty::numstat_counts(out, row)?;
                pretty::stat_path(out, row.from.as_deref(), &row.path)?;
                out.push(b'\n');
            }
        }
        if self.presentation.compact_summary {
            crate::diff_cli::compact_stat(out, &report, format.patch_color, Default::default())?;
        } else if self.stat() {
            pretty::diff_colored(out, &report.diff, format.patch_color)?;
        }
        if self.targets.shortstat {
            pretty::shortstat(out, &report.diff.stats)?;
        }
        if let Some(spec) = &format.dirstat {
            spec.mode.write_parts(
                out,
                report.diff.damage.as_deref().unwrap_or_default(),
                report
                    .diff
                    .stats
                    .iter()
                    .map(|stat| (stat.path.as_slice(), stat)),
            )?;
        }
        if self.presentation.summary {
            crate::diff_cli::write_summary(out, &report.raw)?;
        }
        if let Some(rows) = combined_raw {
            out.extend_from_slice(rows);
        }
        if !patch.is_empty() {
            if out.len() != start {
                out.push(b'\n');
            }
            pretty::write_history_patch(out, &patch, format)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, clap::ValueEnum)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum TagCleanup {
    #[default]
    Strip,
    Whitespace,
    Verbatim,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct TagSigning {
    #[arg(short, long, overrides_with_all = ["no_sign", "local_user"])]
    sign: bool,
    #[arg(short = 'u', long, overrides_with_all = ["no_sign", "sign"])]
    local_user: Option<OsString>,
    #[arg(long, overrides_with_all = ["sign", "local_user"])]
    no_sign: bool,
    #[arg(short = 'l', long, overrides_with = "list", conflicts_with_all = ["delete", "annotate", "message", "force", "sign", "no_sign", "local_user"])]
    list: bool,
    #[arg(short = 'd', long, conflicts_with_all = ["annotate", "message", "force", "sign", "no_sign", "local_user"])]
    delete: bool,
    #[arg(short = 'v', long, conflicts_with_all = ["delete", "annotate", "message", "force", "sign", "no_sign", "local_user", "list"])]
    verify: bool,
    #[arg(short = 'a', long)]
    annotate: bool,
}

// Git parses attached tag line counts as signed, base-zero integers.
// Config size suffixes are not valid here.
fn tag_lines(value: &str) -> std::result::Result<i32, &'static str> {
    if value.is_empty() || value.ends_with(['k', 'K', 'm', 'M', 'g', 'G']) {
        return Err("invalid tag line count");
    }
    let n = rgit_core::store::config_query::parse_integer(value.as_bytes())?;
    i32::try_from(n).map_err(|_| "tag line count out of range")
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct TagOutput {
    /// List the first N message lines (one by default).
    #[arg(short = 'n', value_name = "N", overrides_with = "lines", value_parser = tag_lines, conflicts_with_all = ["delete", "annotate", "message", "force", "sign", "no_sign", "local_user"])]
    lines: Option<i32>,
    #[arg(short = 'm', long)]
    message: Vec<OsString>,
    #[arg(long, value_enum, default_value = "strip", conflicts_with_all = ["list", "delete"])]
    cleanup: TagCleanup,
    #[arg(short = 'f', long)]
    force: bool,
    /// Format each listed tag with `for-each-ref` atoms.
    #[arg(long)]
    format: Option<String>,
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    /// Sort and filter tags case-insensitively.
    #[arg(short = 'i', long)]
    ignore_case: bool,
    names: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct Tag {
    #[command(flatten)]
    signing: TagSigning,
    #[command(flatten)]
    filters: crate::ref_format::RefFilterArgs,
    #[command(flatten)]
    output: TagOutput,
}

impl Tag {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self::default();
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                args.output.names.push(arg.clone());
                continue;
            }
            if args.output.color.fast_parse_flag(s) {
                continue;
            }
            if let Some(key) = s.strip_prefix("--sort=") {
                args.filters.sort.push(key.to_owned());
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--format=") {
                if args.output.format.is_some() {
                    return None;
                }
                args.output.format = Some(fmt.to_owned());
                continue;
            }
            match s {
                "-l" | "--list" => {
                    args.signing.list = true;
                }
                "-i" | "--ignore-case" => {
                    if args.output.ignore_case {
                        return None;
                    }
                    args.output.ignore_case = true;
                }
                "--sort" => {
                    let val = iter.next()?.to_str()?;
                    args.filters.sort.push(val.to_owned());
                }
                "--format" => {
                    if args.output.format.is_some() {
                        return None;
                    }
                    let val = iter.next()?.to_str()?;
                    if val.starts_with('-') {
                        return None;
                    }
                    args.output.format = Some(val.to_owned());
                }
                _ => return None,
            }
        }
        Some(args)
    }

    /// Filters that imply list mode.
    fn filters_list(&self) -> bool {
        let filters = &self.filters;
        !(filters.merged.is_empty()
            && filters.no_merged.is_empty()
            && filters.contains.is_empty()
            && filters.no_contains.is_empty()
            && filters.points_at.is_empty())
    }
}

#[derive(Args)]
pub struct Restore {
    #[command(flatten)]
    file: crate::PathspecFile,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(short, long, overrides_with = "no_patch")]
    patch: bool,
    #[command(flatten)]
    no_patch: crate::shared_args::NoPatchToggleArg,
    #[command(flatten)]
    recursion: crate::submodule_cli::Recursion,
    #[arg(short = 'S', long)]
    staged: bool,
    #[arg(short = 'W', long)]
    worktree: bool,
    /// Restore stage 2 of an unmerged path.
    #[arg(short = '2', long, overrides_with_all = ["ours", "theirs"])]
    ours: bool,
    /// Restore stage 3 of an unmerged path.
    #[arg(short = '3', long, overrides_with_all = ["ours", "theirs"])]
    theirs: bool,
    #[arg(short = 's', long)]
    source: Option<OsString>,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct Rm {
    #[command(flatten)]
    file: crate::PathspecFile,
    #[arg(long)]
    cached: bool,
    #[arg(short = 'r')]
    recursive: bool,
    #[arg(short = 'f', long)]
    force: bool,
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long)]
    sparse: bool,
    #[arg(long)]
    ignore_unmatch: bool,
    #[arg(required_unless_present_any = ["pathspec_from_file","pathspec_file_nul"])]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct Mv {
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(short = 'f', long)]
    force: bool,
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
    #[arg(long)]
    sparse: bool,
    source: OsString,
    destination: OsString,
}

#[derive(Args)]
pub struct Stash {
    #[command(flatten)]
    options: StashPush,
    #[command(subcommand)]
    command: Option<StashCommand>,
}

#[derive(Args)]
struct StashPush {
    #[arg(short, long)]
    quiet: bool,
    /// Save only changes already added to the index.
    #[arg(short = 'S', long)]
    staged: bool,
    #[arg(short, long)]
    patch: bool,
    #[command(flatten)]
    file: crate::PathspecFile,
    #[arg(short = 'm', long)]
    message: Option<OsString>,
    #[arg(short = 'u', long, overrides_with = "all")]
    include_untracked: bool,
    /// Include ignored files as well as untracked files.
    #[arg(short = 'a', long, overrides_with = "include_untracked")]
    all: bool,
    /// Leave changes already added to the index intact.
    #[arg(short = 'k', long, overrides_with = "no_keep_index")]
    keep_index: bool,
    #[arg(long, overrides_with = "keep_index")]
    no_keep_index: bool,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum StashCommand {
    #[command(alias = "save")]
    Push {
        #[command(flatten)]
        options: StashPush,
        #[arg(conflicts_with = "message")]
        description: Option<OsString>,
        /// Stash only these pathspecs (after `--`).
        #[arg(last = true)]
        paths: Vec<OsString>,
    },
    List {
        #[arg(long, visible_alias = "pretty", require_equals = true)]
        format: Option<String>,
    },
    Show {
        #[arg(short = 'p', long)]
        patch: bool,
        #[arg(long)]
        stat: bool,
        #[arg(short='u',long,overrides_with_all=["only_untracked","no_include_untracked"])]
        include_untracked: bool,
        #[arg(long, overrides_with = "only_untracked")]
        no_include_untracked: bool,
        #[arg(long)]
        only_untracked: bool,
        #[arg(default_value = "stash@{0}")]
        stash: String,
    },
    Apply {
        #[arg(short, long)]
        quiet: bool,
        #[arg(long)]
        index: bool,
        stash: Option<String>,
    },
    Pop {
        #[arg(short, long)]
        quiet: bool,
        #[arg(long)]
        index: bool,
        stash: Option<String>,
    },
    Drop {
        #[arg(short, long)]
        quiet: bool,
        stash: Option<String>,
    },
    /// Check out a new branch at the stash base and apply the entry there.
    Branch {
        branch: OsString,
        stash: Option<String>,
    },
    Clear,
}

#[derive(Args)]
pub struct Remote {
    #[arg(short = 'v', long)]
    verbose: bool,
    #[command(subcommand)]
    pub(crate) command: Option<RemoteCommand>,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum RemoteCommand {
    Add {
        name: OsString,
        url: OsString,
    },
    #[command(alias = "rm")]
    Remove {
        name: OsString,
    },
    Rename {
        old: OsString,
        new: OsString,
    },
    GetUrl {
        #[arg(long)]
        push: bool,
        #[arg(long)]
        all: bool,
        name: OsString,
    },
    Prune {
        #[arg(short = 'n', long)]
        dry_run: bool,
        name: OsString,
    },
    Update {
        #[arg(long)]
        prune: bool,
        names: Vec<OsString>,
    },
    SetUrl {
        name: OsString,
        url: OsString,
    },
    Show {
        /// Do not query the remote; describe local tracking state only.
        #[arg(short = 'n')]
        no_query: bool,
        names: Vec<OsString>,
    },
    #[command(group(clap::ArgGroup::new("set_head_mode").required(true).args(["auto", "delete", "branch"])))]
    SetHead {
        #[arg(short = 'a', long)]
        auto: bool,
        #[arg(short = 'd', long)]
        delete: bool,
        name: OsString,
        branch: Option<OsString>,
    },
    SetBranches {
        #[arg(long)]
        add: bool,
        name: OsString,
        #[arg(required = true)]
        branches: Vec<OsString>,
    },
}

fn effective_color_is_always_or_invalid(
    repo: &Repository,
    external: &[rgit_core::store::config_stack::Setting],
    command: &[u8],
) -> bool {
    let entry = repo
        .effective_config_entry(external, b"color", None, command)
        .or_else(|| repo.effective_config_entry(external, b"color", None, b"ui"));
    let Some(entry) = entry else {
        return false;
    };
    match entry
        .value
        .as_deref()
        .map(<[u8]>::to_ascii_lowercase)
        .as_deref()
    {
        Some(b"auto" | b"never") => false,
        Some(b"always") => true,
        _ => entry.boolean().is_err(),
    }
}

pub(crate) fn is_fast_tag_candidate(args: &Tag) -> bool {
    !(args.signing.verify
        || args.signing.delete
        || args.signing.annotate
        || args.signing.sign
        || args.signing.local_user.is_some()
        || !args.output.message.is_empty()
        || args.output.force
        || !args.output.names.is_empty()
        || args.output.lines.is_some()
        || args.output.format.is_some()
        || args.filters_list())
}

/// Fast path for patternless `tag` / `tag -l` / `tag --sort=<key>` when called
/// with an already-opened repository and cached external config.
pub(crate) fn run_tag_fast(
    repo: &Repository,
    args: &Tag,
    external: &[rgit_core::store::config_stack::Setting],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    if !is_fast_tag_candidate(args) {
        return Ok(None);
    }
    if args.output.color.mode_from_settings(b"tag", &[])?.enabled()
        || effective_color_is_always_or_invalid(repo, external, b"tag")
    {
        return Ok(None);
    }
    let mut buf = Vec::new();
    if repo.fast_tag_list_sorted(&args.filters.sort, args.output.ignore_case, &mut buf)? {
        out.write_all(&buf)?;
        out.flush()?;
        return Ok(Some(0));
    }
    Ok(None)
}

pub(crate) fn is_fast_log_candidate(args: &Log) -> bool {
    args.pretty.is_plain_oneline()
        && !args.mode.walk_reflogs
        && !args.targets.graph
        && !args.search_display.follow
        && !args.search_display.show_parents
        && !args.search_display.children
        && !args.search_display.show_trees
        && !args.mode.show_signature
        && !args.mode.remerge_diff
        && !args.search_display.cc
        && !args.search_display.full_combined
        && args.mode.dirstat.is_none()
        && !args.mode.stat
        && !args.order.raw
        && !args.order.numstat
        && !args.mode.patch
        && !args.mode.name_only
        && !args.mode.name_status
        && !args.mode.no_patch
        && !args.mode.quiet.is_quiet()
        && !args.selection.show_pulls
        && !args.filters.active()
        && args.search.pickaxe.is_none()
        && args.search.pickaxe_lines.is_none()
        && args.search.find_object.is_none()
        && args.search.line_trace.is_none()
        && args.targets.paths.is_empty()
        && args.decoration.decorate.is_none()
        && args.decoration.decorate_refs.is_empty()
        && args.decoration.decorate_refs_exclude.is_empty()
        && args.notes.is_empty()
        && !args.order.date_order
        && !args.order.author_date_order
        && !args.order.topo_order
        && !args.order.ignore_missing
        && args.targets.revisions.len() <= 1
}

/// Fast single-session streaming path for plain `log -n N --oneline` when
/// called with an already-opened repository and cached external config.
pub(crate) fn run_log_fast(
    repo: &Repository,
    directory: &Path,
    args: &Log,
    external: &[rgit_core::store::config_stack::Setting],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    if !is_fast_log_candidate(args) || args.targets.filter.parse()?.is_some() {
        return Ok(None);
    }
    let walk = args.walk.options(&args.selection, &args.parents)?;
    let Some(limit) = walk.max_count.filter(|&n| n <= 256) else {
        return Ok(None);
    };
    if walk.skip != 0
        || walk.reverse
        || walk.has_ref_selectors()
        || walk.uses_graph_selection()
        || walk.left_right
        || walk.full_history
        || walk.simplify_merges
        || walk.simplify_by_decoration
        || walk.merges
        || walk.no_merges
        || walk.min_parents.is_some()
        || walk.max_parents.is_some()
        || walk.no_walk
        || walk.maximal_only
    {
        return Ok(None);
    }
    if let Some(entry) = repo.effective_config_entry(external, b"core", None, b"commitgraph")
        && !matches!(entry.boolean(), Ok(true))
    {
        return Ok(None);
    }
    if args
        .pretty
        .explicit_color()
        .mode_from_settings(b"ui", &[])?
        .enabled()
        || effective_color_is_always_or_invalid(repo, external, b"ui")
    {
        return Ok(None);
    }
    if let Some(entry) = repo.effective_config_entry(external, b"log", None, b"decorate")
        && let Some(val) = entry.value.as_deref()
        && !val.eq_ignore_ascii_case(b"no")
        && !val.eq_ignore_ascii_case(b"false")
        && !val.eq_ignore_ascii_case(b"off")
        && val != b"0"
        && !val.eq_ignore_ascii_case(b"auto")
    {
        return Ok(None);
    }
    if !args.pretty.no_mailmap() && repo.worktree_mailmap_is_symlink()? {
        return Ok(None);
    }
    let enc_cfg = repo
        .effective_config_entry(external, b"i18n", None, b"logoutputencoding")
        .or_else(|| repo.effective_config_entry(external, b"i18n", None, b"commitencoding"));
    let enc_bytes = args
        .pretty
        .encoding_arg()
        .map(str::as_bytes)
        .or_else(|| enc_cfg.as_ref().and_then(|e| e.value.as_deref()))
        .unwrap_or(b"UTF-8");
    let Ok(encoding) = rgit_core::log_show::Encoding::parse(enc_bytes) else {
        return Ok(None);
    };
    let core_abbrev = repo
        .effective_config_entry(external, b"core", None, b"abbrev")
        .and_then(|e| e.value);
    let revisions: Vec<&rgit_core::BStr> = if let [rev] = args.targets.revisions.as_slice() {
        let name = os_bytes(rev)?;
        if !args.path_separator && repo.revision_path_exists(directory, name)? {
            return Ok(None);
        }
        vec![name]
    } else {
        Vec::new()
    };
    let mut buf = Vec::new();
    if repo.try_stream_oneline_log(
        &revisions,
        walk.first_parent,
        limit,
        args.pretty.abbrev(),
        args.pretty.no_abbrev_commit(),
        encoding,
        core_abbrev.as_deref(),
        &mut buf,
    )? {
        out.write_all(&buf)?;
        out.flush()?;
        return Ok(Some(0));
    }
    Ok(None)
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let relative = |paths: &[OsString]| -> Result<_> {
        let repo = Repository::discover_history(directory)?;
        let prefix = worktree_prefix(&repo, directory)?;
        paths
            .iter()
            .map(|path| repo_relative(&prefix, os_bytes(path)?))
            .collect::<Result<Vec<_>>>()
    };
    let pathspecs = |paths: &[OsString]| -> Result<_> {
        let repo = Repository::discover_history(directory)?;
        let prefix = crate::ergonomics_cli::prefix(&repo, directory)?;
        crate::pathspec_arguments(&repo, &prefix, paths)
    };
    match command {
        Command::History(HistoryCommand::Log(args)) => {
            let search = &args.search;
            let display = &args.search_display;
            let filter = args.targets.filter.parse()?;
            let repo = Repository::discover_history(directory)?;
            let settings = crate::external_git::settings(directory, Some(&repo), overrides)?;
            crate::configure_quoting(&settings)?;
            let mut format = args.pretty.format_with_settings(
                &repo,
                directory,
                overrides,
                args.filters.has_identity_pattern(),
                &settings,
            )?;
            format.show_parents = display.show_parents;
            let decorate = format.decorations(
                match args
                    .decoration
                    .decorate
                    .as_deref()
                    .filter(|_| !args.decoration.no_decorate)
                {
                    Some("full") => Decorate::Full,
                    Some("short") => Decorate::Short,
                    _ => Decorate::No,
                },
            );
            let decoration_filter = rgit_core::log_show::DecorationFilter {
                include: args
                    .decoration
                    .decorate_refs
                    .iter()
                    .map(|arg| Ok(os_bytes(arg)?.to_vec()))
                    .collect::<Result<_>>()?,
                exclude: args
                    .decoration
                    .decorate_refs_exclude
                    .iter()
                    .map(|arg| Ok(os_bytes(arg)?.to_vec()))
                    .collect::<Result<_>>()?,
                configured: settings
                    .iter()
                    .filter_map(|setting| {
                        let entry = &setting.entry;
                        (entry.section.as_ref() == b"log"
                            && entry.subsection.is_none()
                            && entry.name == b"excludedecoration")
                            .then(|| entry.value.clone())
                            .flatten()
                    })
                    .collect(),
            };
            if args.mode.walk_reflogs {
                if args.targets.revisions.len() > 1
                    || !args.targets.paths.is_empty()
                    || args.targets.graph
                    || display.follow
                    || args.mode.stat
                    || args.order.raw
                    || args.order.numstat
                    || args.mode.dirstat.is_some()
                    || args.mode.patch
                    || args.mode.name_only
                    || args.mode.name_status
                    || search.line_trace.is_some()
                    || search.find_object.is_some()
                    || search.pickaxe.is_some()
                    || search.pickaxe_lines.is_some()
                    || args.filters.active()
                    || filter.is_some()
                    || args.mode.show_signature
                {
                    return Err("unsupported selection or output for a reflog walk".into());
                }
                let name = args
                    .targets
                    .revisions
                    .first()
                    .map(|arg| os_bytes(arg))
                    .transpose()?
                    .unwrap_or(rgit_core::BStr::new(b"HEAD"));
                pretty::reflog(
                    out,
                    &format,
                    name,
                    &args.walk.options(&args.selection, &args.parents)?,
                    Some((decorate, &decoration_filter)),
                )?;
                return Ok(Some(0));
            }
            format.load_notes(&args.notes, &args.pretty, directory, overrides)?;
            let (revisions, path_args) = if display.follow && args.targets.paths.is_empty() {
                let (path, revisions) = args
                    .targets
                    .revisions
                    .split_last()
                    .ok_or("--follow requires one file path")?;
                (revisions, std::slice::from_ref(path))
            } else if args.path_separator {
                (
                    args.targets.revisions.as_slice(),
                    args.targets.paths.as_slice(),
                )
            } else {
                args.targets
                    .revisions
                    .split_at(crate::query_cli::revision_count(
                        &repo,
                        directory,
                        &args.targets.revisions,
                        crate::query_cli::BareRange::PreferRevision,
                    )?)
            };
            let paths = if path_args.is_empty() {
                Vec::new()
            } else if display.follow {
                // A bare repository reads paths from the top of its trees.
                let prefix = crate::ergonomics_cli::prefix(&repo, directory)?;
                crate::ergonomics_cli::path_arguments(&prefix, path_args)?
            } else {
                pathspecs(path_args)?
            };
            let line_trace = search
                .line_trace
                .as_deref()
                .map(|input| -> Result<LineTrace> {
                    let input: &[u8] = os_bytes(input)?;
                    let (range, path) = LineTrace::split_argument(input)?;
                    let path = if repo.work_dir().is_some() {
                        let prefix = worktree_prefix(&repo, directory)?;
                        repo_relative(&prefix, rgit_core::BStr::new(path))?
                    } else {
                        path.to_vec()
                    };
                    Ok(LineTrace::new(path, range)?)
                })
                .transpose()?;
            let stats = args.mode.stat || args.order.numstat;
            let quiet_diff = args.mode.no_patch || args.mode.quiet.is_quiet();
            let mut diff = if quiet_diff {
                HistoryDiff::None
            } else if stats && args.mode.patch {
                HistoryDiff::StatPatch
            } else if stats {
                HistoryDiff::Stat
            } else if args.mode.name_only {
                HistoryDiff::NameOnly
            } else if args.mode.name_status
                || args.order.raw && display.split_merges && !args.mode.patch
            {
                HistoryDiff::NameStatus
            } else if args.mode.patch
                || (display.cc
                    || display.full_combined
                    || args.mode.remerge_diff
                    || line_trace.is_some())
                    && !args.order.raw
            {
                HistoryDiff::Patch
            } else {
                HistoryDiff::None
            };
            let revisions = revisions
                .iter()
                .map(|name| os_bytes(name))
                .collect::<Result<Vec<_>>>()?;
            let mut walk = args.walk.options(&args.selection, &args.parents)?;
            let revisions = if args.order.ignore_missing && !revisions.is_empty() {
                let kept = repo.existing_revisions(&revisions)?;
                if kept.is_empty() && !walk.has_ref_selectors() {
                    return Ok(Some(0));
                }
                kept
            } else {
                revisions
            };
            let first_parent = walk.first_parent;
            walk.include_parents = display.show_parents || display.children;
            use rgit_core::rev_list::Order;
            walk.order = if args.order.date_order {
                Order::Date
            } else if args.order.author_date_order {
                Order::AuthorDate
            } else if args.order.topo_order {
                Order::Topo
            } else {
                Order::Default
            };
            if let Some(params) = &args.mode.dirstat
                && !args.mode.name_only
                && !args.mode.name_status
            {
                let mode = crate::diff_cli::Dirstat::parse(params)?;
                diff = HistoryDiff::Dirstat {
                    mode: mode.mode(),
                    stat: stats,
                    patch: matches!(diff, HistoryDiff::Patch | HistoryDiff::StatPatch),
                };
                format.dirstat = Some(Box::new(pretty::LogDirstat {
                    mode,
                    show_stat: stats,
                }));
            }
            use rgit_core::log_show::MergeDiff;
            let mut similarity = args
                .similarity
                .history_options(&settings, args.targets.find_renames)?;
            if args.order.no_renames {
                similarity.history_renames = Some(false);
                similarity.copies = None;
                similarity.copies_harder = false;
            }
            // Streaming fast path for graph-only `--format` templates
            // (`%H`, `%h`, `%P`, `%p`, `%T`, `%t`, `%ct`, `%m`, literals,
            // `%n`, `%%`, `%xNN`, `%C(...)`) with no diff, graph, filters,
            // pathspecs, notes, decorations, or commit-body metadata: stream
            // directly from validated commit-graph rows into a 64 KiB buffer
            // without inflating commit objects or buffering `Vec<HistoryEntry>`.
            if diff == HistoryDiff::None
                && !args.pretty.is_oneline()
                && let Some(plan) = format.graph_only_plan()
                && !args.order.raw
                && !args.targets.graph
                && !display.follow
                && !display.show_parents
                && !display.children
                && !display.show_trees
                && !args.mode.show_signature
                && !args.mode.remerge_diff
                && args.mode.dirstat.is_none()
                && !args.selection.show_pulls
                && paths.is_empty()
                && !args.filters.active()
                && filter.is_none()
                && search.pickaxe.is_none()
                && search.pickaxe_lines.is_none()
                && search.find_object.is_none()
                && line_trace.is_none()
                && decoration_filter.is_empty()
                && !walk.full_history
                && !walk.simplify_merges
                && !walk.simplify_by_decoration
            {
                let mut buf = Vec::with_capacity(64 * 1024);
                let mut abbrev = None;
                let mut first = true;
                let streamed = repo.try_stream_graph_log(
                    &revisions,
                    &walk,
                    plan.needs_tree,
                    plan.needs_parents,
                    |row| -> Result<()> {
                        format.render_graph_row(&mut buf, &row, &mut abbrev, first)?;
                        first = false;
                        if buf.len() >= 64 * 1024 {
                            out.write_all(&buf)?;
                            buf.clear();
                        }
                        Ok(())
                    },
                )?;
                if streamed {
                    if !buf.is_empty() {
                        out.write_all(&buf)?;
                    }
                    return Ok(Some(0));
                }
            }
            let history_options = HistoryOptions {
                walk,
                filters: args.filters.options()?,
                paths: &paths,
                diff,
                similarity,
                graph: args.targets.graph,
                show_pulls: args.selection.show_pulls,
                find_object: search
                    .find_object
                    .as_deref()
                    .map(|arg| -> Result<_> { Ok(repo.resolve(os_bytes(arg)?)?) })
                    .transpose()?,
                show_trees: display.show_trees,
                pickaxe: search
                    .pickaxe
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                pickaxe_regex: search.pickaxe_regex,
                pickaxe_lines: search
                    .pickaxe_lines
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                line_trace: line_trace.as_ref(),
                pickaxe_all: search.pickaxe_all,
                follow: display.follow,
                decorate: if decoration_filter.is_empty() {
                    decorate
                } else {
                    Decorate::No
                },
                abbreviation: args.pretty.abbrev(),
            };
            let merge_diff = if display.cc {
                MergeDiff::Combined
            } else if display.full_combined {
                MergeDiff::FullCombined
            } else if display.split_merges {
                MergeDiff::Separate
            } else if args.mode.remerge_diff {
                MergeDiff::Remerge
            } else {
                MergeDiff::Ordinary
            };
            let (mut history, needed, combined_ctx) =
                if args.order.raw && (display.cc || display.full_combined) {
                    repo.history_diff_report_with_combined(
                        &revisions,
                        history_options,
                        Some(format.mailmap()),
                        filter.as_ref(),
                        merge_diff,
                    )?
                } else {
                    let (history, needed) = repo.history_diff_report(
                        &revisions,
                        history_options,
                        Some(format.mailmap()),
                        filter.as_ref(),
                        merge_diff,
                    )?;
                    (history, needed, None)
                };
            crate::diff_cli::warn_rename_limit(needed);
            if args.order.raw {
                let selection = rgit_core::log_show::ShowDiff {
                    style: HistoryDiff::None,
                    paths: &paths,
                    similarity,
                    filter: filter.as_ref(),
                };
                args.raw_history(&repo, &mut history, &selection, first_parent, combined_ctx)?;
            }
            if !decoration_filter.is_empty() {
                repo.decorate_filtered(&mut history, decorate, &decoration_filter)?;
            }
            if display.children {
                format.index_children(&history);
            }
            if display.no_color_moved {
                format.moved = Default::default();
            } else if let Some(mode) = &display.color_moved {
                format.moved = rgit_core::diff_options::moved::ColorMoved::parse(mode.as_bytes())?;
            }
            let mut output = Vec::new();
            let launcher = external_git::GpgLauncher {
                repo: &repo,
                settings: &settings,
            };
            let mut verifier = args
                .mode
                .show_signature
                .then(|| signing_cli::verifier(&repo, &launcher, gpg::Trust::Undefined))
                .transpose()?;
            pretty::history(
                &mut output,
                &history,
                &format,
                args.targets.graph,
                if args.order.numstat {
                    pretty::StatFormat::Numstat
                } else {
                    pretty::StatFormat::Full
                },
                &mut verifier,
            )?;
            out.write_all(&output)?;
        }
        Command::Daily(DailyCommand::Show(args)) => {
            let filter = args.combined.filter.parse()?;
            let repo = Repository::discover_history(directory)?;
            let settings = external_git::settings(directory, Some(&repo), overrides)?;
            let similarity = args
                .similarity
                .history_options(&settings, args.combined.find_renames)?;
            let mut format = args.pretty.format_with_settings(
                &repo,
                directory,
                overrides,
                args.filters.has_identity_pattern(),
                &settings,
            )?;
            format.load_notes(&args.notes, &args.pretty, directory, overrides)?;
            let combined = args.combined.full || args.combined.cc;
            let split = args.presentation.split_merges;
            let separate =
                !combined && !args.mode.remerge_diff && (split || args.presentation.first_parent)
                    || args.extra_output() && !args.targets.name_only && !args.targets.name_status
                    || args.mode.remerge_diff && (args.mode.raw || args.mode.binary)
                    || !combined
                        && args.mode.raw
                        && (args.targets.name_only
                            || args.targets.name_status
                            || args.targets.shortstat);
            let dirs = (!args.presentation.dirstat.is_empty())
                .then(|| crate::diff_cli::Dirstat::parse(&args.presentation.dirstat.join(",")))
                .transpose()?;
            let diff = if !separate && (args.mode.raw || args.mode.binary) {
                HistoryDiff::None
            } else {
                args.style(dirs.as_ref())
            };
            if let Some(mode) = dirs {
                format.dirstat = Some(Box::new(pretty::LogDirstat {
                    mode,
                    show_stat: args.stat() || args.mode.numstat || args.targets.shortstat,
                }));
            }
            let mut output = Vec::new();
            let launcher = external_git::GpgLauncher {
                repo: &repo,
                settings: &settings,
            };
            let mut verifier = args
                .mode
                .show_signature
                .then(|| signing_cli::verifier(&repo, &launcher, gpg::Trust::Undefined))
                .transpose()?;
            let (revisions, path_args) = if args.path_separator {
                (
                    args.targets.revisions.as_slice(),
                    args.targets.paths.as_slice(),
                )
            } else {
                args.targets
                    .revisions
                    .split_at(crate::query_cli::revision_count(
                        &repo,
                        directory,
                        &args.targets.revisions,
                        crate::query_cli::BareRange::CheckAmbiguity,
                    )?)
            };
            // Plain show defaults to a dense combined patch for merges.
            // Even an empty intersection has a separator after the header.
            let combined_mode = combined
                || !args.mode.remerge_diff
                    && (diff != HistoryDiff::None || !path_args.is_empty() || filter.is_some());
            let paths = crate::investigation::pathspecs(&repo, directory, path_args)?;
            let default = [OsString::from("HEAD")];
            let revisions = if revisions.is_empty() {
                &default
            } else {
                revisions
            };
            let selection = rgit_core::log_show::ShowDiff {
                style: diff,
                similarity,
                paths: &paths,
                filter: filter.as_ref(),
            };
            let walked =
                args.walked_commits(&repo, revisions, &selection, separate, format.mailmap())?;
            let mut filters = if walked.is_none() && args.filters.active() {
                Some(args.filters.options()?.compile()?)
            } else {
                None
            };
            let mut needed = walked.as_ref().map(|(_, limit)| *limit).unwrap_or_default();
            let mut skip = if walked.is_none() {
                args.limits.skip()
            } else {
                0
            };
            // Walked entries already carry the source tip, effective parents,
            // abbreviations and filtered changes from a shared read session.
            let operands = if walked.is_some() { &[] } else { revisions };
            let commits = walked
                .into_iter()
                .flat_map(|(entries, _)| entries)
                .map(|entry| {
                    Ok((
                        vec![rgit_core::log_show::ShowObject::Commit(Box::new(entry))],
                        rgit_core::RenameWarning::default(),
                    ))
                });
            let objects = operands.iter().map(|revision| -> Result<_> {
                Ok(repo.show_object_filtered_report(
                    os_bytes(revision)?,
                    Decorate::No,
                    args.pretty.abbrev(),
                    if separate {
                        // Select against each requested parent below.
                        rgit_core::log_show::ShowDiff {
                            style: HistoryDiff::None,
                            similarity,
                            paths: &[],
                            filter: None,
                        }
                    } else {
                        rgit_core::log_show::ShowDiff { ..selection }
                    },
                    filters.as_mut().map(|f| (f, format.mailmap())),
                )?)
            });
            let mut seen = std::collections::BTreeSet::new();
            let mut decorations = repo.history_decorations(format.decorations(Decorate::No))?;
            let ((), deferred) = similarity.with_rename_warnings(|| -> Result<()> {
                'revisions: for result in commits.chain(objects) {
                    let (mut shown, limit) = result?;
                    needed.include(limit);
                    if let Some(rgit_core::log_show::ShowObject::Commit(entry)) = shown.last_mut() {
                        let fresh = seen.insert(entry.id);
                        if fresh && skip == 0 {
                            entry.decorations = decorations.remove(&entry.id).unwrap_or_default();
                        } else {
                            // Only distinct peeled commits count towards --skip.
                            // Tags keep their own message even if the commit is skipped.
                            if fresh {
                                skip -= 1;
                            }
                            shown.pop();
                        }
                    }
                    let starts_with_tag = matches!(
                        shown.first(),
                        Some(rgit_core::log_show::ShowObject::Tag { .. })
                    );
                    let select_by_parent =
                        split && (combined || args.mode.remerge_diff) && !paths.is_empty();
                    if select_by_parent
                        && let Some(rgit_core::log_show::ShowObject::Commit(entry)) = shown.last()
                        && entry.display_parents.len() > 1
                        && !repo.show_merge_matches_paths(
                            entry,
                            &paths,
                            args.presentation.first_parent,
                        )?
                    {
                        continue;
                    }
                    if separate {
                        if starts_with_tag && !output.is_empty() {
                            output.push(b'\n');
                        }
                        for object in &mut shown {
                            if let rgit_core::log_show::ShowObject::Commit(entry) = object {
                                args.write_sections(
                                    &repo,
                                    entry,
                                    &selection,
                                    &format,
                                    &mut verifier,
                                    &mut output,
                                )?;
                            } else {
                                pretty::objects(
                                    &mut output,
                                    std::slice::from_ref(object),
                                    &format,
                                    args.stats(),
                                    &mut verifier,
                                )?;
                            }
                        }
                        continue;
                    }
                    let mut combined = None;
                    if combined_mode && (!args.targets.no_patch || !paths.is_empty()) {
                        for object in &shown {
                            if let rgit_core::log_show::ShowObject::Commit(entry) = object
                                && entry.display_parents.len() > 1
                            {
                                combined = crate::tree_plumbing_cli::show_combined(
                                    &repo,
                                    entry,
                                    &paths,
                                    args,
                                    similarity,
                                    filter.as_ref(),
                                )?;
                                if combined.is_none() {
                                    if !select_by_parent {
                                        continue 'revisions;
                                    }
                                    // The merge was selected, but no path changed
                                    // relative to every parent. Stats are still
                                    // computed against the first parent.
                                    let mut listing = Vec::new();
                                    if args.stat() || args.numstat() || args.targets.shortstat {
                                        for report in repo.show_diff_sections(
                                            entry,
                                            &rgit_core::log_show::ShowDiff {
                                                style: HistoryDiff::Stat,
                                                ..selection
                                            },
                                            true,
                                            Default::default(),
                                            false,
                                        )? {
                                            args.write_report(
                                                &mut listing,
                                                &repo,
                                                report,
                                                &format,
                                                None,
                                            )?;
                                        }
                                    }
                                    combined = Some(listing);
                                }
                                if args.targets.no_patch {
                                    combined = None;
                                }
                            }
                        }
                    }
                    if args.mode.remerge_diff {
                        for object in &mut shown {
                            if let rgit_core::log_show::ShowObject::Commit(entry) = object
                                && let Some(report) =
                                    repo.remerge_diff(entry.id, &paths, filter.as_ref(), diff)?
                            {
                                if report.raw.is_empty()
                                    && (!paths.is_empty() && !select_by_parent || filter.is_some())
                                {
                                    continue 'revisions;
                                }
                                entry.set_remerge(report, diff);
                            }
                        }
                    }
                    if !output.is_empty()
                        && (starts_with_tag
                            || matches!(
                                shown.first(),
                                Some(rgit_core::log_show::ShowObject::Commit(_))
                            ) && (format.separates() || args.separated_template))
                    {
                        output.push(b'\n');
                    }
                    pretty::objects(&mut output, &shown, &format, args.stats(), &mut verifier)?;
                    if let Some(listing) = combined {
                        // show emits a separator even when dense filtering hid the
                        // entire patch. With --no-commit-id Git defers the metadata.
                        if args.combined.no_commit_id {
                            out.write_all(&listing)?;
                        } else {
                            if !output.is_empty() {
                                output.push(b'\n');
                            }
                            output.extend_from_slice(&listing);
                        }
                    } else if args.mode.binary || args.mode.raw {
                        for object in &shown {
                            if let rgit_core::log_show::ShowObject::Commit(entry) = object {
                                crate::tree_plumbing_cli::show_pairs(
                                    &repo,
                                    entry,
                                    args,
                                    &paths,
                                    similarity,
                                    filter.as_ref(),
                                    &mut output,
                                )?;
                            }
                        }
                    }
                }
                Ok(())
            })?;
            needed.include(deferred);
            crate::diff_cli::warn_rename_limit(needed);
            out.write_all(&output)?;
        }
        Command::Daily(DailyCommand::Tag(args)) => {
            if args.signing.verify {
                if args.output.names.is_empty() {
                    return Err("tag -v requires at least one tag name".into());
                }
                return crate::signing_cli::verify_objects(
                    rgit_core::ObjectKind::Tag,
                    directory,
                    overrides,
                    &args.output.names,
                    crate::signing_cli::VerifyDisplay {
                        format: args.output.format.as_deref(),
                        raw: false,
                        verbose: false,
                    },
                    out,
                )
                .map(Some);
            }
            let names = args
                .output
                .names
                .iter()
                .map(|name| bytes(name))
                .collect::<Result<Vec<_>>>()?;
            if args.signing.list
                // The -1 sentinel leaves Git's normal mode selection intact.
                || args.output.lines.is_some_and(|n| n != -1)
                || args.filters_list()
                || names.is_empty()
                    && !args.signing.delete
                    && args.output.message.is_empty()
                    && !args.output.force
                    && !args.signing.annotate
                    && !args.signing.sign
                    && args.signing.local_user.is_none()
            {
                if args.output.format.is_none()
                    && let Some(n @ ..=-2) = args.output.lines
                {
                    return Err(format!("positive value expected contents:lines={n}").into());
                }
                let lines_format = args.output.lines.filter(|&n| n > 0).map(|n| {
                    format!("%(align:15,left)%(refname:strip=2)%(end) %(contents:lines={n})")
                });
                let format = args.output.format.as_deref().or(lines_format.as_deref());
                if format.is_some()
                    || args.output.ignore_case
                    || args.filters_list()
                    || !args.filters.sort.is_empty()
                {
                    let repo = Repository::discover_history(directory)?;
                    let _color =
                        args.output
                            .color
                            .mode(b"tag", directory, Some(&repo), overrides)?;
                    crate::ref_format::run(
                        &repo,
                        &crate::ref_format::Listing {
                            options: None,
                            source: rgit_core::ref_format::RefSource::Tags,
                            format: format.unwrap_or("%(refname:strip=2)"),
                            filters: &args.filters,
                            ignore_case: args.output.ignore_case,
                            count: None,
                            patterns: &names.iter().map(|name| name.to_vec()).collect::<Vec<_>>(),
                            directory,
                            overrides,
                        },
                        out,
                    )?;
                } else {
                    let _color = args.output.color.mode(b"tag", directory, None, overrides)?;
                    let local = LocalRepository::discover_tags(directory)?;
                    for name in local.tags(&names)? {
                        out.write_all(&name)?;
                        out.write_all(b"\n")?;
                    }
                }
            } else if args.signing.delete {
                let local = LocalRepository::discover_tags(directory)?;
                if names.is_empty() {
                    return Err("tag -d requires a name".into());
                }
                for name in names {
                    let id = local.delete_tag(name)?;
                    out.write_all(b"Deleted tag '")?;
                    out.write_all(name)?;
                    writeln!(out, "' (was {})", &id.to_string()[..7])?;
                }
            } else {
                let local = LocalRepository::discover_tags(directory)?;
                let (name, target) = match names.as_slice() {
                    [name] => (*name, b"HEAD".as_slice()),
                    [name, target] => (*name, *target),
                    _ => return Err("tag requires a name and at most one target".into()),
                };
                let repo = Repository::discover_history(directory)?;
                let settings = external_git::settings(directory, Some(&repo), overrides)?;
                let launcher = external_git::GpgLauncher {
                    repo: &repo,
                    settings: &settings,
                };
                let requested = if let Some(key) = &args.signing.local_user {
                    Signing::Key(bytes(key)?)
                } else if args.signing.sign {
                    Signing::On
                } else if args.signing.no_sign {
                    Signing::Off
                } else {
                    Signing::Config
                };
                let annotate = args.signing.annotate || !args.output.message.is_empty();
                let signing = signing_cli::configured(requested, &launcher, b"tag", annotate)?;
                let annotation = if annotate || !matches!(signing, Signing::Off) {
                    let signed = committer(&repo)?;
                    let raw = if args.output.message.is_empty() {
                        external_git::edit(&repo, &settings, b"", false)?
                    } else {
                        args.output
                            .message
                            .iter()
                            .map(|message| bytes(message))
                            .collect::<Result<Vec<_>>>()?
                            .join(b"\n\n".as_slice())
                    };
                    let message = match args.output.cleanup {
                        TagCleanup::Strip => edited_message(&raw),
                        TagCleanup::Whitespace => stripspace(&raw),
                        TagCleanup::Verbatim => raw,
                    };
                    if args.output.message.is_empty() && message.is_empty() {
                        return Err("aborting tag due to empty tag message".into());
                    }
                    (Some(signed), message)
                } else {
                    (None, Vec::new())
                };
                local.create_tag_with_signing(
                    name,
                    target,
                    annotation.0.as_ref().map(|s| (s, annotation.1.as_slice())),
                    args.output.force,
                    signing,
                )?;
            }
        }
        Command::Daily(DailyCommand::Restore(args)) => {
            use rgit_core::write::CheckoutStage;
            if args.recursion.recurse_submodules && (args.patch || args.ours || args.theirs) {
                return Err(
                    "recursive restore with patch or stage selection is unsupported".into(),
                );
            }
            let side = if args.ours {
                Some(CheckoutStage::Ours)
            } else if args.theirs {
                Some(CheckoutStage::Theirs)
            } else {
                None
            };
            if side.is_some() {
                if args.staged {
                    return Err("'--ours' or '--theirs' cannot be used with --staged".into());
                }
                if args.source.is_some() {
                    return Err("'--merge', '--ours', or '--theirs' cannot be used when checking out of a tree".into());
                }
            }
            let raw = args
                .file
                .read(directory, &args.paths, args.patch.then_some("--patch"))?;
            if args.patch {
                use rgit_core::{DiffSource, write::ApplyTarget};
                let repo = Repository::discover_history(directory)?;
                let revision = args.source.as_deref().map(os_bytes).transpose()?;
                let (source, target) = match (args.staged, args.worktree, revision) {
                    (true, true, tree) => (
                        DiffSource::TreeToWorktree(
                            tree.unwrap_or_else(|| rgit_core::BStr::new(b"HEAD")),
                        ),
                        ApplyTarget::Both,
                    ),
                    (true, false, Some(tree)) => {
                        (DiffSource::TreeToIndex(tree), ApplyTarget::Index)
                    }
                    (true, false, None) => (DiffSource::HeadToIndex, ApplyTarget::Index),
                    (false, _, Some(tree)) => {
                        (DiffSource::TreeToWorktree(tree), ApplyTarget::Worktree)
                    }
                    (false, _, None) => (DiffSource::IndexToWorktree, ApplyTarget::Worktree),
                };
                crate::patch_cli::interactive(
                    &repo,
                    directory,
                    &args.paths,
                    source,
                    target,
                    true,
                    out,
                )?;
                return Ok(Some(0));
            }
            if raw.is_empty() {
                return Err("you must specify path(s) to restore".into());
            }
            let paths = pathspecs(&raw)?;
            let revision = args
                .source
                .as_ref()
                .map(|source| bytes(source))
                .transpose()?;
            let local = LocalRepository::discover_tags(directory)?;
            let result = if let Some(stage) = side {
                // Restore defaults to no overlay: a missing side of a
                // modify/delete conflict removes the worktree leaf.
                local
                    .checkout_paths_with_overlay(&paths, None, stage, false, false)
                    .map(|_| ())
            } else {
                local.restore_with_recursion(
                    &paths,
                    args.staged,
                    args.worktree,
                    revision,
                    args.recursion.recurse_submodules,
                )
            };
            result.map_err(|error| crate::pathspec_no_match(error, &paths, &raw, false))?;
            let _ = args.quiet.is_quiet();
            let _ = args.no_patch.no_patch;
        }
        Command::Daily(DailyCommand::Rm(args)) => {
            let raw = args.file.read(directory, &args.paths, None)?;
            if raw.is_empty() {
                return Err("No pathspec was given. Which files should I remove?".into());
            }
            let paths = {
                let repo = Repository::discover_history(directory)?;
                let prefix = worktree_prefix(&repo, directory)?;
                crate::cwd_pathspec_arguments(&repo, &prefix, &raw)?
            };
            let options = rgit_core::write::RemoveOptions {
                cached: args.cached,
                recursive: args.recursive,
                force: args.force,
                dry_run: args.dry_run,
                sparse: args.sparse,
                ignore_unmatch: args.ignore_unmatch,
            };
            let result =
                LocalRepository::discover_tags(directory)?.remove_with_options(&paths, options);
            if let Err(rgit_core::Error::Other(inner)) = &result
                && let Some(issue) = inner.downcast_ref::<rgit_core::write::RemovalRefusal>()
            {
                diagnostic!("error: {issue}");
                return Ok(Some(1));
            }
            let removed =
                result.map_err(|error| crate::pathspec_no_match(error, &paths, &raw, true))?;
            if !removed.outside.is_empty() {
                diagnostic!(
                    "The following paths and/or pathspecs matched paths that exist\noutside of your sparse-checkout definition, so will not be\nupdated in the index:"
                );
                for path in &removed.outside {
                    diagnostic!("{}", rgit_core::BStr::new(path));
                }
                if removed.paths.is_empty() {
                    return Ok(Some(1));
                }
            }
            if !args.quiet {
                for path in removed.paths {
                    out.write_all(b"rm '")?;
                    out.write_all(&path)?;
                    out.write_all(b"'\n")?;
                }
            }
        }
        Command::Daily(DailyCommand::Mv(args)) => {
            let paths = relative(&[args.source.clone(), args.destination.clone()])?;
            let repo = LocalRepository::discover_tags(directory)?;
            if args.dry_run {
                let moves =
                    repo.move_selected(&paths[0], &paths[1], args.force, args.sparse, true)?;
                for (from, to) in &moves {
                    out.write_all(b"Checking rename of '")?;
                    out.write_all(from)?;
                    out.write_all(b"' to '")?;
                    out.write_all(to)?;
                    out.write_all(b"'\n")?;
                }
                for (from, to) in moves {
                    out.write_all(b"Renaming ")?;
                    out.write_all(&from)?;
                    out.write_all(b" to ")?;
                    out.write_all(&to)?;
                    out.write_all(b"\n")?;
                }
            } else {
                let moves = if args.verbose.is_verbose() {
                    repo.move_selected(&paths[0], &paths[1], args.force, args.sparse, true)?
                } else {
                    Vec::new()
                };
                repo.move_selected(&paths[0], &paths[1], args.force, args.sparse, false)?;
                for (from, to) in moves {
                    out.write_all(b"Renaming ")?;
                    out.write_all(&from)?;
                    out.write_all(b" to ")?;
                    out.write_all(&to)?;
                    out.write_all(b"\n")?;
                }
            }
        }
        Command::Daily(DailyCommand::Stash(args)) => {
            return stash(args, directory, overrides, out).map(Some);
        }
        Command::Daily(DailyCommand::Remote(args)) => {
            if let Some(code) = remote(args, &LocalRepository::discover_tags(directory)?, out)? {
                return Ok(Some(code));
            }
        }
        Command::Daily(DailyCommand::Config(args)) => {
            return crate::config_cli::run(args, directory, overrides, out).map(Some);
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn bytes(arg: &OsString) -> Result<&[u8]> {
    Ok(os_bytes(arg)?.as_ref())
}

fn committer(repo: &Repository) -> Result<rgit_core::write::Signature> {
    identity(repo, "COMMITTER", current_seconds()?)
}

fn current_seconds() -> Result<i64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

fn remote(args: &Remote, local: &LocalRepository, out: &mut impl Write) -> Result<Option<u8>> {
    match &args.command {
        Some(RemoteCommand::Add { name, url }) => local.add_remote(bytes(name)?, bytes(url)?)?,
        Some(RemoteCommand::Remove { name }) => local.remove_remote(bytes(name)?)?,
        Some(RemoteCommand::Rename { old, new }) => {
            local.rename_remote(bytes(old)?, bytes(new)?)?
        }
        Some(RemoteCommand::SetUrl { name, url }) => {
            local.set_remote_url(bytes(name)?, bytes(url)?)?
        }
        Some(RemoteCommand::GetUrl { name, push, all }) => {
            let remotes = local.remotes()?;
            let Some(remote) = remotes.get(bytes(name)?) else {
                diagnostic!("error: No such remote '{}'", bytes(name)?.escape_ascii());
                return Ok(Some(2));
            };
            let urls = if *push && !remote.push.is_empty() {
                &remote.push
            } else {
                &remote.fetch
            };
            if urls.is_empty() {
                return Err("remote has no URL".into());
            }
            for url in urls {
                out.write_all(url)?;
                out.write_all(b"\n")?;
                if !all {
                    break;
                }
            }
        }
        Some(RemoteCommand::SetBranches {
            add,
            name,
            branches,
        }) => {
            let name = bytes(name)?;
            if !local.remotes()?.contains_key(name) {
                diagnostic!("error: No such remote '{}'", name.escape_ascii());
                return Ok(Some(2));
            }
            let branches = branches.iter().map(bytes).collect::<Result<Vec<_>>>()?;
            local.set_remote_branches(name, &branches, *add)?;
        }
        Some(
            RemoteCommand::Prune { .. }
            | RemoteCommand::Update { .. }
            | RemoteCommand::Show { .. }
            | RemoteCommand::SetHead { .. },
        ) => {
            unreachable!("handled by transport")
        }
        None => {
            for (name, urls) in local.remotes()? {
                if args.verbose {
                    for url in &urls.fetch {
                        out.write_all(&[name.as_slice(), b"\t", url, b" (fetch)\n"].concat())?;
                    }
                    for url in if urls.push.is_empty() {
                        &urls.fetch
                    } else {
                        &urls.push
                    } {
                        out.write_all(&[name.as_slice(), b"\t", url, b" (push)\n"].concat())?;
                    }
                } else {
                    out.write_all(&name)?;
                    out.write_all(b"\n")?;
                }
            }
        }
    }
    Ok(None)
}

fn stash(
    args: &Stash,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let local = LocalRepository::discover_tags(directory)?;
    let push = |options: &StashPush,
                description: Option<&OsString>,
                paths: &[OsString],
                out: &mut dyn Write|
     -> Result<()> {
        let repo = Repository::discover_history(directory)?;
        let prefix = worktree_prefix(&repo, directory)?;
        let paths = options
            .file
            .read(directory, paths, options.patch.then_some("--patch"))?;
        if options.patch && (options.all || options.include_untracked) {
            return Err("cannot combine --patch with --include-untracked or --all".into());
        }
        if options.staged && (options.all || options.include_untracked) {
            return Err(crate::PathspecReport {
                message: "Can't use --staged and --include-untracked or --all at the same time"
                    .into(),
                code: 1,
            }
            .into());
        }
        let specs = if paths.is_empty() {
            Vec::new()
        } else {
            crate::pathspec_arguments(&repo, &prefix, &paths)?
        };
        let message = options
            .message
            .as_ref()
            .or(description)
            .map(bytes)
            .transpose()?;
        let now = current_seconds()?;
        let author = identity(&repo, "AUTHOR", now)?;
        let committer = identity(&repo, "COMMITTER", now)?;
        let result = if options.patch {
            local.push_stash_patch(
                message,
                !options.no_keep_index,
                (&author, &committer),
                &specs,
                &mut crate::runner::stdin(),
                out,
            )
        } else {
            local.push_stash_paths(
                message,
                if options.staged {
                    StashFiles::Staged
                } else if options.all {
                    StashFiles::All
                } else if options.include_untracked {
                    StashFiles::Untracked
                } else {
                    StashFiles::Tracked
                },
                options.keep_index,
                &author,
                &committer,
                &specs,
            )
        };
        if let Err(error) = &result {
            if error.no_staged_changes() {
                return Err(crate::PathspecReport {
                    message: error.to_string(),
                    code: 128,
                }
                .into());
            }
            if let Some((summary, path)) = error.staged_stash_conflict() {
                if !options.quiet {
                    out.write_all(b"Saved working directory and index state ")?;
                    out.write_all(summary)?;
                    out.write_all(b"\n")?;
                }
                return Err(crate::PathspecReport {
                    message: format!(
                        "error: {}: patch does not apply\nCannot remove worktree changes",
                        rgit_core::BStr::new(path)
                    ),
                    code: 128,
                }
                .into());
            }
        }
        if let Err(rgit_core::Error::Other(error)) = &result
            && let Some(rgit_core::write::StashPathspecNoMatch(items)) = error.downcast_ref()
        {
            // C Git names each item in its internal `:(prefix:N)` form.
            let mut message = String::new();
            for item in items {
                let position = specs.iter().position(|spec| spec == item);
                let shown = if item.starts_with(b":") {
                    rgit_core::BStr::new(item).to_string()
                } else {
                    let prefix_len = position
                        .and_then(|at| paths.get(at))
                        .and_then(|raw| {
                            rgit_core::pathspec::Pathspec::parse(
                                os_bytes(raw).ok()?,
                                &prefix,
                                &rgit_core::pathspec::Defaults::default(),
                            )
                            .ok()
                        })
                        .map_or(0, |spec| spec.prefix_len);
                    format!(":(prefix:{prefix_len}){}", rgit_core::BStr::new(item))
                };
                message.push_str(&format!(
                    "error: pathspec '{shown}' did not match any file(s) known to git\n"
                ));
            }
            message.push_str("Did you forget to 'git add'?");
            return Err(crate::PathspecReport { message, code: 128 }.into());
        }
        let saved = result?;
        if options.quiet {
            return Ok(());
        }
        if let Some(summary) = saved {
            out.write_all(b"Saved working directory and index state ")?;
            out.write_all(&summary)?;
            out.write_all(b"\n")?;
        } else {
            out.write_all(b"No local changes to save\n")?;
        }
        Ok(())
    };
    let top = &args.options;
    if args.command.is_some()
        && (top.quiet
            || top.file.pathspec_from_file.is_some()
            || top.file.pathspec_file_nul
            || top.patch
            || top.staged
            || top.all
            || top.include_untracked
            || top.message.is_some()
            || top.keep_index
            || top.no_keep_index)
    {
        return Err("place stash push options after the subcommand".into());
    }
    match &args.command {
        None => push(&args.options, None, &[], out)?,
        Some(StashCommand::Push {
            options,
            description,
            paths,
        }) => push(options, description.as_ref(), paths, out)?,
        Some(StashCommand::List { format }) => {
            let entries = local.stashes()?;
            if let Some(template) = format {
                if entries.is_empty() {
                    return Ok(0);
                }
                let repo = Repository::discover_history(directory)?;
                let pretty = pretty::PrettyArgs::with_format(template.clone());
                let format = pretty.format(&repo, directory, overrides, false)?;
                pretty::reflog(
                    out,
                    &format,
                    rgit_core::BStr::new(b"refs/stash"),
                    &Default::default(),
                    None,
                )?;
                return Ok(0);
            }
            for (position, entry) in entries.iter().enumerate() {
                write!(out, "stash@{{{position}}}: ")?;
                out.write_all(&entry.message)?;
                out.write_all(b"\n")?;
            }
        }
        Some(StashCommand::Show {
            patch,
            stat,
            stash,
            include_untracked,
            no_include_untracked,
            only_untracked,
        }) => {
            let repo = Repository::discover_history(directory)?;
            let settings = crate::external_git::settings(directory, Some(&repo), overrides)?;
            let configured = |key, default| -> Result<bool> {
                Ok(crate::external_git::setting(&settings, b"stash", None, key)
                    .map(|s| s.entry.boolean())
                    .transpose()?
                    .unwrap_or(default))
            };
            let (stat, patch) = if *stat || *patch {
                (*stat, *patch)
            } else {
                (
                    configured(b"showstat", true)?,
                    configured(b"showpatch", false)?,
                )
            };
            let extra = *only_untracked
                || *include_untracked
                || !no_include_untracked && configured(b"showincludeuntracked", false)?;
            let mut diff = local.show_stash(
                &repo,
                stash_number(stash)?,
                !only_untracked,
                extra,
                stat,
                patch,
            )?;
            let body = std::mem::take(&mut diff.patch);
            if !diff.stats.is_empty() {
                pretty::diff(out, &diff)?;
                if !body.is_empty() {
                    writeln!(out)?;
                }
            }
            if !body.is_empty() {
                out.write_all(&crate::patch_cli::abbreviate_index(
                    &body,
                    &mut repo.abbreviations(None)?,
                )?)?;
            }
        }
        Some(StashCommand::Apply {
            quiet: _,
            index,
            stash,
        }) => {
            let (_, conflicts) = local.apply_stash_with_conflicts(
                stash_selector(stash.as_deref())?,
                false,
                *index,
            )?;
            if !conflicts.is_empty() {
                for path in &conflicts {
                    writeln!(
                        out,
                        "CONFLICT (content): Merge conflict in {}",
                        String::from_utf8_lossy(path)
                    )?;
                }
                return Ok(1);
            }
        }
        Some(StashCommand::Pop {
            quiet,
            index,
            stash,
        }) => {
            let number = stash_selector(stash.as_deref())?;
            let (entry, conflicts) = local.apply_stash_with_conflicts(number, true, *index)?;
            if !conflicts.is_empty() {
                for path in &conflicts {
                    writeln!(
                        out,
                        "CONFLICT (content): Merge conflict in {}",
                        String::from_utf8_lossy(path)
                    )?;
                }
                if !*quiet {
                    writeln!(out, "The stash entry is kept in case you need it again.")?;
                }
                return Ok(1);
            }
            if !*quiet && let Some(entry) = entry {
                dropped(out, stash.as_deref(), number, &entry.id)?;
            }
        }
        Some(StashCommand::Drop { quiet, stash }) => {
            let number = stash_selector(stash.as_deref())?;
            let id = local.drop_stash(number)?;
            if !*quiet {
                dropped(out, stash.as_deref(), number, &id)?;
            }
        }
        Some(StashCommand::Branch { branch, stash }) => {
            let number = stash_selector(stash.as_deref())?;
            let name = bytes(branch)?;
            let repo = Repository::discover_history(directory)?;
            let hook = crate::CheckoutHook::new(&repo, directory, overrides)?;
            let entry = local.stash_branch(name, number)?;
            diagnostic!("Switched to a new branch '{}'", branch.to_string_lossy());
            dropped(out, stash.as_deref(), number, &entry.id)?;
            return hook.finish(&repo, true);
        }
        Some(StashCommand::Clear) => local.clear_stashes()?,
    }
    Ok(0)
}

/// Git names the dropped entry as given when it was a `stash@{n}` selector,
/// and as `refs/stash@{n}` otherwise.
fn dropped(
    out: &mut impl Write,
    given: Option<&str>,
    number: usize,
    id: &rgit_core::ObjectId,
) -> Result<()> {
    match given {
        Some(given) if given.starts_with("stash@{") || given.starts_with("refs/stash@{") => {
            writeln!(out, "Dropped {given} ({id})")?;
        }
        _ => writeln!(out, "Dropped refs/stash@{{{number}}} ({id})")?,
    }
    Ok(())
}

fn stash_selector(value: Option<&str>) -> Result<usize> {
    value.map_or(Ok(0), stash_number)
}

fn stash_number(value: &str) -> Result<usize> {
    if value == "stash" || value == "refs/stash" {
        return Ok(0);
    }
    let stripped = value.strip_prefix("refs/").unwrap_or(value);
    let stripped = stripped
        .strip_prefix("stash@{")
        .and_then(|text| text.strip_suffix('}'))
        .unwrap_or(stripped);
    Ok(stripped.parse()?)
}
