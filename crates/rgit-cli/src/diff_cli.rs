use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

use clap::Args;
use rgit_core::{
    BStr, DiffRange, DiffRangeEndpoints, DiffReport, DiffRequest, DiffSource, ObjectId, Repository,
    SimilarityOptions, diff_no_index_with_hash,
    diff_options::{
        ContentDiff, DiffAlgorithm, DiffFilter, Whitespace, WhitespaceError, WhitespaceRules,
        moved::{ColorMoved, ColorMovedWs},
    },
    diff_plumbing::RawDiff,
    log_show::HistoryDiff,
    store::HashKind,
    submodule::{IgnoreSubmodules, SubmoduleFormat},
};

use crate::{
    Result, investigation, os_bytes, pretty, rename_threshold, write_entry_path, write_quoted_path,
};
use rgit_core::diff_options::{WordDriver, WordSegment, word_segments_for};

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct SimilarityArgs {
    /// Limit exhaustive rename detection (0 for unlimited).
    #[arg(
        short = 'l',
        value_name = "NUM",
        allow_negative_numbers = true,
        overrides_with = "rename_limit"
    )]
    rename_limit: Option<i32>,
    #[arg(long, num_args = 0..=1, default_missing_value = "50%", require_equals = true)]
    find_copies: Vec<String>,
    #[arg(long)]
    find_copies_harder: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "/", require_equals = true, overrides_with = "break_rewrites")]
    break_rewrites: Option<String>,
}

pub(crate) fn warn_rename_limit(warning: rgit_core::RenameWarning) {
    let needed = warning.needed;
    if needed != 0 {
        if warning.modified_only {
            diagnostic!("warning: only found copies from modified paths due to too many files.");
        } else {
            diagnostic!("warning: exhaustive rename detection was skipped due to too many files.");
        }
        diagnostic!(
            "warning: you may want to set your diff.renameLimit variable to at least {needed} and retry the command."
        );
    }
}

impl SimilarityArgs {
    fn configured_limit(
        &self,
        settings: &[rgit_core::store::config_stack::Setting],
    ) -> Result<Option<usize>> {
        let configured = crate::external_git::setting(settings, b"diff", None, b"renamelimit")
            .map(|setting| {
                let value = setting.entry.value.as_deref().unwrap_or_default();
                SimilarityOptions::parse_rename_limit(value).map_err(|reason| {
                    format!(
                        "bad numeric config value '{}' for 'diff.renamelimit': {reason}",
                        String::from_utf8_lossy(value)
                    )
                })
            })
            .transpose()?;
        Ok(self
            .rename_limit
            .and_then(|n| usize::try_from(n).ok())
            .or(configured))
    }

    pub(crate) fn history_options(
        &self,
        settings: &[rgit_core::store::config_stack::Setting],
        explicit: bool,
    ) -> Result<SimilarityOptions> {
        let mut options = self.options()?;
        options.rename_limit = self.configured_limit(settings)?;
        let configured = crate::external_git::setting(settings, b"diff", None, b"renames");
        options.history_renames = Some(match configured {
            _ if explicit || options.copies.is_some() => true,
            Some(setting)
                if setting
                    .entry
                    .value
                    .as_deref()
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"copies")) =>
            {
                options.copies = Some(50);
                true
            }
            Some(setting) => setting.entry.boolean()?,
            None => true,
        });
        Ok(options)
    }

    pub(crate) fn options(&self) -> Result<SimilarityOptions> {
        let rewrites = self
            .break_rewrites
            .as_deref()
            .map(|spec| -> Result<_> {
                let (source, patch) = spec.split_once('/').unwrap_or((spec, ""));
                let threshold = |value: &str, default| {
                    if value.is_empty() {
                        Ok(default)
                    } else {
                        rename_threshold(value)
                    }
                };
                Ok((threshold(source, 50)?, threshold(patch, 60)?))
            })
            .transpose()?;
        Ok(SimilarityOptions {
            rename_limit: self.rename_limit.and_then(|n| usize::try_from(n).ok()),
            history_renames: None,
            copies: self
                .find_copies
                .last()
                .map(String::as_str)
                .map(rename_threshold)
                .transpose()?,
            copies_harder: self.find_copies_harder || self.find_copies.len() > 1,
            rewrites,
        })
    }
}

#[derive(Args)]
#[group(skip)]
pub(crate) struct DiffArgs {
    // Only flattened groups live here: clap builds each group in its own
    // frame, so a parse never holds this builder and a large child at once.
    #[command(flatten)]
    output: DiffOutput,
    #[command(flatten)]
    history: DiffHistory,
    #[command(flatten)]
    search: DiffSearch,
    #[command(flatten)]
    summaries: DiffSummaries,
    #[command(flatten)]
    content: DiffContent,
    #[command(flatten)]
    similarity: SimilarityArgs,
    #[command(flatten)]
    selection: DiffSelection,
    #[command(flatten)]
    extra: DiffPresentation,
    #[command(flatten)]
    prefixes: PatchPrefixes,
    #[command(flatten)]
    drivers: DiffDrivers,
    #[command(flatten)]
    merges: CombinedArgs,
    #[arg(skip)]
    pub(crate) path_separator: bool,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffSearch {
    #[arg(short = 'S', conflicts_with = "pickaxe_lines")]
    pickaxe: Option<OsString>,
    #[arg(short = 'G')]
    pickaxe_lines: Option<OsString>,
    #[arg(long, conflicts_with_all=["pickaxe","pickaxe_lines","pickaxe_all"])]
    find_object: Option<OsString>,
    #[arg(long, requires = "pickaxe")]
    pickaxe_regex: bool,
    #[arg(long)]
    pickaxe_all: bool,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="", overrides_with="no_relative")]
    relative: Option<OsString>,
    #[arg(long, overrides_with = "relative")]
    no_relative: bool,
    #[arg(long)]
    inter_hunk_context: Option<usize>,
    #[arg(short = 'W', long)]
    function_context: bool,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffPresentation {
    #[arg(short = 'O')]
    order_file: Option<OsString>,
    #[arg(long, overrides_with = "skip_to")]
    rotate_to: Option<OsString>,
    #[arg(long, overrides_with = "rotate_to")]
    skip_to: Option<OsString>,
    #[arg(long, conflicts_with = "no_index")]
    merge_base: bool,
    #[arg(short = 'R')]
    reverse: bool,
    #[arg(long)]
    max_depth: Option<i32>,
    #[arg(long)]
    ws_error_highlight: Option<String>,
    #[arg(long, overrides_with = "no_indent_heuristic")]
    indent_heuristic: bool,
    #[arg(long, overrides_with = "indent_heuristic")]
    no_indent_heuristic: bool,
}

/// Both reset flags set *both* sides at that point in the argument list.
/// Keep an explicit prefix only when it follows the last reset.
#[derive(Args, Default)]
#[group(skip)]
struct PrefixArgs {
    #[arg(long, overrides_with = "src_prefix", require_equals = true)]
    src_prefix: Option<OsString>,
    #[arg(long, overrides_with = "dst_prefix", require_equals = true)]
    dst_prefix: Option<OsString>,
    #[arg(long, overrides_with_all = ["default_prefix", "no_prefix"])]
    no_prefix: bool,
    #[arg(long, overrides_with_all = ["default_prefix", "no_prefix"])]
    default_prefix: bool,
}

#[derive(Default)]
pub(crate) struct PatchPrefixes(PrefixArgs);

impl clap::Args for PatchPrefixes {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        PrefixArgs::augment_args(cmd)
    }
    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        PrefixArgs::augment_args_for_update(cmd)
    }
}

impl clap::FromArgMatches for PatchPrefixes {
    fn from_arg_matches(m: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        let mut args = PrefixArgs::from_arg_matches(m)?;
        let reset = if args.no_prefix {
            m.index_of("no_prefix")
        } else if args.default_prefix {
            m.index_of("default_prefix")
        } else {
            None
        };
        if m.index_of("src_prefix") < reset {
            args.src_prefix = None;
        }
        if m.index_of("dst_prefix") < reset {
            args.dst_prefix = None;
        }
        Ok(Self(args))
    }

    fn update_from_arg_matches(
        &mut self,
        m: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(m)?;
        Ok(())
    }
}

impl PatchPrefixes {
    pub(crate) fn resolve<'a>(&'a self, defaults: [&'a [u8]; 2]) -> Result<[&'a [u8]; 2]> {
        let args = &self.0;
        let [left, right] = if args.no_prefix {
            [b"".as_slice(); 2]
        } else if args.default_prefix {
            [b"a/".as_slice(), b"b/"]
        } else {
            defaults
        };
        Ok([
            args.src_prefix
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map_or(left, AsRef::as_ref),
            args.dst_prefix
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map_or(right, AsRef::as_ref),
        ])
    }
}

pub(crate) fn merge_base(repo: &Repository, left: &BStr, right: &BStr) -> Result<String> {
    match repo.diff_merge_base(left, right)?.as_slice() {
        [] => Err("no merge base found".into()),
        [only] => Ok(only.to_string()),
        _ => Err("multiple merge bases found".into()),
    }
}

/// Repeated --diff-filter options accumulate. An empty argument alone
/// leaves history selection (including empty commits) unchanged.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct DiffFilterArgs {
    #[arg(long, value_name = "FILTER")]
    diff_filter: Vec<String>,
}

impl DiffFilterArgs {
    pub(crate) fn parse(&self) -> Result<Option<DiffFilter>> {
        match DiffFilter::selection(&self.diff_filter.concat()) {
            Ok(filter) => Ok(filter),
            Err(error) => {
                for value in &self.diff_filter {
                    if let Some(bad) = value
                        .chars()
                        .find(|c| DiffFilter::parse(&c.to_string()).is_err())
                    {
                        return Err(crate::PathspecReport {
                            message: format!(
                                "error: unknown change class '{bad}' in --diff-filter={value}"
                            ),
                            code: 129,
                        }
                        .into());
                    }
                }
                Err(error.into())
            }
        }
    }
}

/// What to compare and which renames, filters and submodules apply.
#[derive(Args, Default)]
#[group(skip)]
struct DiffSelection {
    #[arg(long, alias = "staged", conflicts_with = "no_index")]
    cached: bool,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(short = 'M', long, num_args = 0..=1, default_missing_value = "50%", require_equals = true, overrides_with = "no_renames")]
    find_renames: Option<String>,
    #[command(flatten)]
    filter: DiffFilterArgs,
    #[arg(long)]
    no_index: bool,
    #[arg(num_args = 0..=33)]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

// Flattened groups keep each generated clap builder frame small: x86_64
// debug frames grow by several KiB per argument, and the parser stack tests
// run on 256 KiB threads.
#[derive(Args, Default)]
#[group(skip)]
struct DiffDrivers {
    #[arg(long)]
    no_ext_diff: bool,
    #[arg(long, overrides_with = "no_textconv")]
    textconv: bool,
    #[arg(long, overrides_with = "textconv")]
    no_textconv: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "log", require_equals = true)]
    submodule: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "all", require_equals = true)]
    ignore_submodules: Option<String>,
}

#[derive(Args, Default)]
#[group(skip)]
struct CombinedArgs {
    /// Dense combined diff (`--cc`), the default for unmerged paths.
    #[arg(long = "cc")]
    cc: bool,
    /// Full combined diff, keeping hunks taken from one parent.
    #[arg(short = 'c', long = "combined")]
    combined: bool,
}

/// Statistics and summaries, which replace the patch unless `-p` is given.
#[derive(Args, Default)]
#[group(skip)]
struct DiffSummaries {
    #[arg(long, conflicts_with="diff_exclusive",num_args=0..=1,require_equals=true,default_missing_value="")]
    stat: Option<String>,
    #[arg(long, conflicts_with = "diff_exclusive")]
    compact_summary: bool,
    #[arg(long)]
    stat_name_width: Option<usize>,
    #[arg(long)]
    stat_width: Option<usize>,
    #[arg(long)]
    stat_graph_width: Option<usize>,
    #[arg(long)]
    stat_count: Option<usize>,
    #[arg(long, conflicts_with = "diff_exclusive")]
    numstat: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    shortstat: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    summary: bool,
    #[arg(long, conflicts_with = "diff_exclusive", num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "PARAMS")]
    #[arg(visible_alias = "dirstat-by-file")]
    dirstat: Vec<String>,
    #[arg(
        short = 'p',
        short_alias = 'u',
        long = "patch",
        overrides_with = "no_patch",
        conflicts_with = "diff_exclusive"
    )]
    patch: bool,
    #[arg(
        short = 's',
        long = "no-patch",
        overrides_with = "patch",
        conflicts_with = "diff_exclusive"
    )]
    no_patch: bool,
}

impl DiffSummaries {
    fn show_stat(&self) -> bool {
        self.stat.is_some() || self.compact_summary
    }
}

// Git parses the history options even though diff compares only endpoints.
#[derive(Args)]
#[group(skip)]
struct DiffHistory {
    #[command(flatten)]
    limits: crate::history_cli::WalkLimits,
    #[arg(long, alias="pretty", num_args=0..=1, require_equals=true, default_missing_value="medium", action=clap::ArgAction::Append)]
    format: Vec<String>,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffOutput {
    #[command(flatten)]
    colors: DiffColors,
    #[arg(long, group = "diff_exclusive")]
    name_only: bool,
    #[arg(long, group = "diff_exclusive")]
    name_status: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(long)]
    exit_code: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    raw: bool,
    #[arg(long, num_args = 0..=1, require_equals = true,
          value_parser = crate::history_cli::abbreviation, overrides_with_all = ["abbrev", "no_abbrev"])]
    abbrev: Option<usize>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long)]
    full_index: bool,
    #[arg(long, group = "diff_exclusive")]
    check: bool,
    /// Color moved lines differently (no, default, plain, blocks, zebra, dimmed-zebra).
    #[arg(long, num_args = 0..=1, default_missing_value = "default", require_equals = true, overrides_with = "no_color_moved")]
    color_moved: Option<String>,
    #[arg(long, overrides_with = "color_moved")]
    no_color_moved: bool,
    /// Whitespace handling for --color-moved (no, ignore-space-at-eol, ignore-space-change, ignore-all-space, allow-indentation-change).
    #[arg(long, value_name = "MODES", overrides_with = "no_color_moved_ws")]
    color_moved_ws: Option<String>,
    #[arg(long, overrides_with = "color_moved_ws")]
    no_color_moved_ws: bool,
}

#[derive(Args, Default)]
#[group(skip)]
struct DiffContent {
    #[arg(long)]
    binary: bool,
    #[arg(long,overrides_with_all=["patience","histogram","minimal","diff_algorithm"])]
    anchored: Vec<OsString>,
    #[arg(long, overrides_with_all = ["patience", "histogram", "minimal"])]
    diff_algorithm: Option<String>,
    #[arg(long, overrides_with_all = ["diff_algorithm", "histogram", "minimal"])]
    patience: bool,
    #[arg(long, overrides_with_all = ["diff_algorithm", "patience", "minimal"])]
    histogram: bool,
    #[arg(long, overrides_with_all = ["diff_algorithm", "patience", "histogram"])]
    minimal: bool,
    #[arg(short = 'U', long, num_args = 0..=1, default_missing_value = "3", require_equals = true)]
    unified: Option<usize>,
    #[arg(short = 'w', long)]
    ignore_all_space: bool,
    #[arg(short = 'b', long)]
    ignore_space_change: bool,
    #[arg(long)]
    ignore_blank_lines: bool,
    #[arg(long)]
    ignore_space_at_eol: bool,
    #[arg(long)]
    ignore_cr_at_eol: bool,
}

#[derive(Args)]
#[group(skip)]
struct WordArgs {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "plain", value_parser = ["plain", "porcelain", "none", "color"])]
    word_diff: Option<String>,
    // clap records an argument index only for a value. NUL cannot
    // occur in argv and distinguishes bare --color-words from an empty ERE.
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "REGEX", default_missing_value = "\0")]
    color_words: Option<OsString>,
}

/// Both color word modes enable color at their position in argv. A later
/// --color or --no-color changes the palette without changing word grouping.
#[derive(Default)]
struct DiffColors {
    color: crate::terminal::ColorArgs,
    mode: Option<WordDiff>,
    regex: Option<OsString>,
    force: bool,
}

impl clap::Args for DiffColors {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        WordArgs::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        WordArgs::augment_args_for_update(cmd)
    }
}

impl clap::FromArgMatches for DiffColors {
    fn from_arg_matches(m: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        let args = WordArgs::from_arg_matches(m)?;
        let alias = m.index_of("color_words");
        let word = m.index_of("word_diff");
        let explicit = if m.get_flag("no_color") {
            m.index_of("no_color")
        } else {
            m.index_of("color")
        };
        let mode = if alias > word {
            Some(WordDiff::Color)
        } else {
            match args.word_diff.as_deref() {
                Some("plain") => Some(WordDiff::Plain),
                Some("porcelain") => Some(WordDiff::Porcelain),
                Some("color") => Some(WordDiff::Color),
                _ => None,
            }
        };
        Ok(Self {
            color: args.color,
            mode,
            regex: args.color_words.filter(|s| s != "\0"),
            force: alias > explicit
                || (args.word_diff.as_deref() == Some("color") && word > explicit),
        })
    }

    fn update_from_arg_matches(
        &mut self,
        m: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(m)?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordDiff {
    Color,
    Plain,
    Porcelain,
}

/// Zero-Clap fast-path mirror of `DiffArgs` (omits only the unused
/// `history: DiffHistory` field whose `WalkLimits` lives in `history_cli`).
#[derive(Default)]
pub(crate) struct FastDiffArgs {
    output: DiffOutput,
    search: DiffSearch,
    summaries: DiffSummaries,
    content: DiffContent,
    similarity: SimilarityArgs,
    selection: DiffSelection,
    extra: DiffPresentation,
    prefixes: PatchPrefixes,
    drivers: DiffDrivers,
    merges: CombinedArgs,
    pub(crate) path_separator: bool,
}

impl FastDiffArgs {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
    ) -> Result<u8> {
        DiffView {
            output: &self.output,
            history: None,
            search: &self.search,
            summaries: &self.summaries,
            content: &self.content,
            similarity: &self.similarity,
            selection: &self.selection,
            extra: &self.extra,
            prefixes: &self.prefixes,
            drivers: &self.drivers,
            merges: &self.merges,
            path_separator: self.path_separator,
        }
        .run(directory, overrides, out)
    }

    /// Zero-Clap fast parser for common `diff` invocations.
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(Self, bool)> {
        let mut args = Self::default();
        let mut separator = false;
        let mut exclusive_used = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            if separator {
                args.selection.paths.push(arg.clone());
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
                if args.selection.revisions.len() >= 33 {
                    return None;
                }
                args.selection.revisions.push(arg.clone());
                continue;
            }
            match s {
                "--cached" | "--staged" => args.selection.cached = true,
                "--stat" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.stat = Some(String::new());
                }
                "--compact-summary" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.compact_summary = true;
                }
                "--numstat" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.numstat = true;
                }
                "--shortstat" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.shortstat = true;
                }
                "--summary" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.summary = true;
                }
                "--name-only" => {
                    if exclusive_used
                        || args.summaries.stat.is_some()
                        || args.summaries.compact_summary
                        || args.summaries.numstat
                        || args.summaries.shortstat
                        || args.summaries.summary
                        || args.output.raw
                        || args.summaries.patch
                        || args.summaries.no_patch
                    {
                        return None;
                    }
                    exclusive_used = true;
                    args.output.name_only = true;
                }
                "--name-status" => {
                    if exclusive_used
                        || args.summaries.stat.is_some()
                        || args.summaries.compact_summary
                        || args.summaries.numstat
                        || args.summaries.shortstat
                        || args.summaries.summary
                        || args.output.raw
                        || args.summaries.patch
                        || args.summaries.no_patch
                    {
                        return None;
                    }
                    exclusive_used = true;
                    args.output.name_status = true;
                }
                "--raw" => {
                    if exclusive_used {
                        return None;
                    }
                    args.output.raw = true;
                }
                "-p" | "-u" | "--patch" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.patch = true;
                    args.summaries.no_patch = false;
                }
                "-s" | "--no-patch" => {
                    if exclusive_used {
                        return None;
                    }
                    args.summaries.no_patch = true;
                    args.summaries.patch = false;
                }
                "--no-renames" => {
                    args.selection.no_renames = true;
                    args.selection.find_renames = None;
                }
                "--quiet" => args.output.quiet = true,
                "--exit-code" => args.output.exit_code = true,
                "-z" => args.output.nul = true,
                "--no-ext-diff" => args.drivers.no_ext_diff = true,
                "--histogram" => {
                    args.content.histogram = true;
                    args.content.patience = false;
                    args.content.minimal = false;
                    args.content.diff_algorithm = None;
                }
                "--patience" => {
                    args.content.patience = true;
                    args.content.histogram = false;
                    args.content.minimal = false;
                    args.content.diff_algorithm = None;
                }
                "--minimal" => {
                    args.content.minimal = true;
                    args.content.histogram = false;
                    args.content.patience = false;
                    args.content.diff_algorithm = None;
                }
                "--diff-algorithm" => {
                    let val = iter.next()?.to_str()?;
                    args.content.diff_algorithm = Some(val.to_owned());
                    args.content.histogram = false;
                    args.content.patience = false;
                    args.content.minimal = false;
                }
                "-w" | "--ignore-all-space" => args.content.ignore_all_space = true,
                "-b" | "--ignore-space-change" => args.content.ignore_space_change = true,
                "--ignore-blank-lines" => args.content.ignore_blank_lines = true,
                "--ignore-space-at-eol" => args.content.ignore_space_at_eol = true,
                "--ignore-cr-at-eol" => args.content.ignore_cr_at_eol = true,
                "--full-index" => args.output.full_index = true,
                "--no-abbrev" => {
                    args.output.no_abbrev.no_abbrev = true;
                    args.output.abbrev = None;
                }
                "--color-moved" => {
                    args.output.color_moved = Some("default".to_owned());
                    args.output.no_color_moved = false;
                }
                "--no-color-moved" => {
                    args.output.no_color_moved = true;
                    args.output.color_moved = None;
                }
                _ => {
                    if let Some(val) = s.strip_prefix("--diff-algorithm=") {
                        args.content.diff_algorithm = Some(val.to_owned());
                        args.content.histogram = false;
                        args.content.patience = false;
                        args.content.minimal = false;
                    } else if let Some(val) = s.strip_prefix("--color-moved=") {
                        args.output.color_moved = Some(val.to_owned());
                        args.output.no_color_moved = false;
                    } else if let Some(val) = s.strip_prefix("--unified=") {
                        args.content.unified = Some(val.parse::<usize>().ok()?);
                    } else if let Some(val) = s.strip_prefix("-U")
                        && !val.is_empty()
                    {
                        args.content.unified = Some(val.parse::<usize>().ok()?);
                    } else {
                        let val = s.strip_prefix("--abbrev=")?;
                        let n = crate::history_cli::abbreviation(val).ok()?;
                        args.output.abbrev = Some(n);
                        args.output.no_abbrev.no_abbrev = false;
                    }
                }
            }
        }
        Some((args, separator))
    }
}

impl DiffArgs {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
    ) -> Result<u8> {
        DiffView {
            output: &self.output,
            history: Some(&self.history),
            search: &self.search,
            summaries: &self.summaries,
            content: &self.content,
            similarity: &self.similarity,
            selection: &self.selection,
            extra: &self.extra,
            prefixes: &self.prefixes,
            drivers: &self.drivers,
            merges: &self.merges,
            path_separator: self.path_separator,
        }
        .run(directory, overrides, out)
    }
}

struct DiffView<'a> {
    output: &'a DiffOutput,
    history: Option<&'a DiffHistory>,
    search: &'a DiffSearch,
    summaries: &'a DiffSummaries,
    content: &'a DiffContent,
    similarity: &'a SimilarityArgs,
    selection: &'a DiffSelection,
    extra: &'a DiffPresentation,
    prefixes: &'a PatchPrefixes,
    drivers: &'a DiffDrivers,
    merges: &'a CombinedArgs,
    path_separator: bool,
}

impl DiffView<'_> {
    fn run(&self, directory: &Path, overrides: &[OsString], out: &mut impl Write) -> Result<u8> {
        if let Some(history) = self.history {
            crate::pretty::validated_format(&history.format)?;
        }
        let filter = self.selection.filter.parse()?.unwrap_or_default();
        let colors = &self.output.colors;
        let word_diff = colors.mode;
        let dirstat = (!self.summaries.dirstat.is_empty())
            .then(|| Dirstat::parse(&self.summaries.dirstat.join(",")))
            .transpose()?;
        let summaries = self.summaries.show_stat()
            || self.summaries.numstat
            || self.summaries.shortstat
            || self.summaries.summary
            || dirstat.is_some();
        // Statistics and raw rows replace the patch unless -p asks for both.
        let also_patch = (summaries || self.output.raw)
            && self.summaries.patch
            && !self.summaries.no_patch
            && !self.output.quiet
            && !self.output.check;
        let style = if self.output.quiet || self.output.check || self.summaries.no_patch {
            HistoryDiff::None
        } else if summaries {
            HistoryDiff::Stat
        } else if self.output.name_only || self.output.name_status || self.output.raw {
            HistoryDiff::None
        } else {
            HistoryDiff::Patch
        };
        let whitespace = if self.content.ignore_all_space {
            Whitespace::All
        } else if self.content.ignore_space_change {
            Whitespace::Change
        } else if self.content.ignore_space_at_eol {
            Whitespace::AtEol
        } else if self.content.ignore_cr_at_eol {
            Whitespace::CrAtEol
        } else {
            Whitespace::Exact
        };
        let anchors = self
            .content
            .anchored
            .iter()
            .map(|v| Ok(os_bytes(v)?.to_vec()))
            .collect::<Result<Vec<_>>>()?;
        let start = self
            .extra
            .skip_to
            .as_deref()
            .or(self.extra.rotate_to.as_deref())
            .map(os_bytes)
            .transpose()?;
        let mut request = DiffRequest {
            dirstat_changes: dirstat
                .as_ref()
                .is_some_and(|d| d.mode != DirstatMode::Lines),
            relative: b"",
            pickaxe: rgit_core::history_filter::PickaxeOptions {
                needle: self
                    .search
                    .pickaxe
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                lines: self
                    .search
                    .pickaxe_lines
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                object: None,
                regex: self.search.pickaxe_regex,
                all: self.search.pickaxe_all,
            },
            order: rgit_core::diff_options::DiffOrder {
                patterns: &[],
                start: start.map(AsRef::as_ref),
                skip: self.extra.skip_to.is_some(),
            },
            combined: if self.merges.combined && !self.merges.cc {
                rgit_core::Combined::Full
            } else {
                rgit_core::Combined::Dense
            },
            style,
            renames: if self.selection.no_renames {
                None
            } else {
                self.selection
                    .find_renames
                    .as_deref()
                    .map(rename_threshold)
                    .transpose()?
                    .or(self.selection.no_index.then_some(50))
            },
            similarity: if self.selection.no_renames {
                SimilarityOptions {
                    rewrites: self.similarity.options()?.rewrites,
                    ..SimilarityOptions::default()
                }
            } else {
                self.similarity.options()?
            },
            content: ContentDiff {
                anchors: &anchors,
                textconv_drivers: &[],
                config_settings: None,
                indent_heuristic: (self.extra.indent_heuristic || self.extra.no_indent_heuristic)
                    .then_some(self.extra.indent_heuristic),
                prefixes: [b"a/", b"b/"],
                reverse_prefixes: self.extra.reverse,
                suppress_blank_empty: false,
                context: self.content.unified.unwrap_or(3),
                inter_hunk_context: self.search.inter_hunk_context.unwrap_or(0),
                function_context: self.search.function_context,
                whitespace,
                ignore_blank_lines: self.content.ignore_blank_lines,
                binary: self.content.binary,
                big_file_threshold: ContentDiff::default().big_file_threshold,
                algorithm: if self.content.patience || !anchors.is_empty() {
                    Some(DiffAlgorithm::Patience)
                } else if self.content.histogram {
                    Some(DiffAlgorithm::Histogram)
                } else if self.content.minimal {
                    Some(DiffAlgorithm::Minimal)
                } else {
                    self.content
                        .diff_algorithm
                        .as_ref()
                        .map(|name| DiffAlgorithm::parse(name.as_bytes()))
                        .transpose()?
                },
                auto_abbrev: self.output.abbrev.is_none() && !self.output.no_abbrev.no_abbrev,
                abbreviation: if self.output.full_index || self.output.no_abbrev.no_abbrev {
                    None
                } else {
                    Some(self.output.abbrev.unwrap_or(7))
                },
            },
            filter: &filter,
            raw: self.output.raw || self.selection.no_index && self.output.name_status,
            check: self.output.check && !self.output.quiet,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: self
                .drivers
                .ignore_submodules
                .as_deref()
                .map(|value| IgnoreSubmodules::parse(value.as_bytes()))
                .transpose()?,
            whitespace: None,
        };
        let repo = if self.selection.no_index {
            crate::external_git::discover(directory)?
        } else {
            Some(Repository::discover_history(directory)?)
        };
        if let Some(value) = self.search.find_object.as_deref() {
            request.pickaxe.object = Some(
                repo.as_ref()
                    .ok_or("--find-object requires a repository")?
                    .resolve(os_bytes(value)?)?,
            );
        }
        let settings = crate::external_git::settings(directory, repo.as_ref(), overrides)?;
        let mut abbrev = if self.output.no_abbrev.no_abbrev {
            Some(repo.as_ref().map_or(64, |r| r.object_hash().byte_len() * 2))
        } else {
            self.output.abbrev
        };
        if self.selection.no_index
            && let Some(raw) = crate::external_git::setting(&settings, b"core", None, b"abbrev")
                .and_then(|s| s.entry.value.as_deref())
            && !raw.eq_ignore_ascii_case(b"auto")
        {
            let width = repo.as_ref().map_or(40, |r| r.object_hash().byte_len() * 2);
            let n = if [b"no".as_slice(), b"false", b"off"]
                .iter()
                .any(|v| raw.eq_ignore_ascii_case(v))
            {
                width
            } else {
                usize::try_from(rgit_core::store::config_query::parse_integer(raw)?)?
            };
            if !(4..=i32::MAX as usize).contains(&n) {
                return Err("core.abbrev length out of range".into());
            }
            if abbrev.is_none() {
                abbrev = Some(n.min(width));
                request.content.auto_abbrev = false;
                if !self.output.full_index {
                    request.content.abbreviation = abbrev;
                }
            }
        }
        if repo.is_some() {
            crate::configure_quoting(&settings)?;
        }
        let textconv_drivers: Vec<_> = settings
            .iter()
            .map(|s| &s.entry)
            .filter(|e| {
                !self.drivers.no_textconv && e.section.as_ref() == b"diff" && e.name == b"textconv"
            })
            .filter_map(|e| e.subsection.as_deref())
            .collect();
        request.content.textconv_drivers = &textconv_drivers;
        request.content.config_settings = Some(&settings);
        let setting = |key: &[u8]| {
            crate::external_git::setting(&settings, b"diff", None, key).map(|s| &s.entry)
        };
        request.similarity.rename_limit = self.similarity.configured_limit(&settings)?;
        let no_prefix = setting(b"noprefix")
            .map(|e| e.boolean())
            .transpose()?
            .unwrap_or(false);
        let mnemonic = setting(b"mnemonicprefix")
            .map(|e| e.boolean())
            .transpose()?
            .unwrap_or(false);
        let tree_prefixes: [&[u8]; 2] = if no_prefix {
            [b"", b""]
        } else if mnemonic {
            [b"a/", b"b/"]
        } else {
            [
                setting(b"srcprefix")
                    .and_then(|e| e.value.as_deref())
                    .unwrap_or(b"a/"),
                setting(b"dstprefix")
                    .and_then(|e| e.value.as_deref())
                    .unwrap_or(b"b/"),
            ]
        };
        let prefixes = |source| {
            self.prefixes.resolve(if mnemonic && !no_prefix {
                match source {
                    None => [b"1/", b"2/"],
                    Some(DiffSource::IndexToWorktree) => [b"i/", b"w/"],
                    Some(DiffSource::TreeToWorktree(_)) => [b"c/", b"w/"],
                    Some(DiffSource::HeadToIndex | DiffSource::TreeToIndex(_)) => [b"c/", b"i/"],
                    Some(DiffSource::Trees(..) | DiffSource::TreesById(..)) => [b"a/", b"b/"],
                }
            } else {
                tree_prefixes
            })
        };
        // Combined revisions can render before the ordinary source selection.
        request.content.prefixes = if self.selection.no_index {
            prefixes(None)?
        } else {
            self.prefixes.resolve(tree_prefixes)?
        };
        let context = |key: &[u8], default| -> Result<usize> {
            let Some(value) = setting(key).and_then(|e| e.value.as_deref()) else {
                return Ok(default);
            };
            Ok(usize::try_from(
                rgit_core::store::config_query::parse_integer(value)?,
            )?)
        };
        if request.content.indent_heuristic.is_none() {
            request.content.indent_heuristic = Some(
                setting(b"indentheuristic")
                    .map(|e| e.boolean())
                    .transpose()?
                    .unwrap_or(true),
            );
        }
        if let Some(entry) = setting(b"suppressblankempty") {
            request.content.suppress_blank_empty = entry.boolean()?;
        }
        if self.content.unified.is_none() {
            request.content.context = context(b"context", 3)?;
        }
        if self.search.inter_hunk_context.is_none() {
            request.content.inter_hunk_context = context(b"interhunkcontext", 0)?;
        }
        if !self.selection.no_renames
            && self.selection.find_renames.is_none()
            && !self.selection.no_index
        {
            match setting(b"renames") {
                Some(entry)
                    if entry
                        .value
                        .as_deref()
                        .is_some_and(|v| v.eq_ignore_ascii_case(b"copies")) =>
                {
                    request.similarity.copies.get_or_insert(50);
                }
                Some(entry) if !entry.boolean()? => {}
                _ => request.renames = Some(50),
            }
        }
        let relative;
        if !self.search.no_relative
            && (self.search.relative.is_some()
                || setting(b"relative")
                    .map(|e| e.boolean())
                    .transpose()?
                    .unwrap_or(false))
        {
            relative = match (&self.search.relative, &repo) {
                (Some(value), _) if !value.is_empty() => os_bytes(value)?.to_vec(),
                (_, Some(repo)) if repo.work_dir().is_some() => {
                    let mut prefix = crate::worktree_prefix(repo, directory)?;
                    if !prefix.is_empty() {
                        prefix.push(b'/');
                    }
                    prefix
                }
                _ => Vec::new(),
            };
            request.relative = &relative;
        }
        let configured = crate::external_git::setting(&settings, b"diff", None, b"orderfile")
            .and_then(|s| s.entry.value.as_deref())
            .map(crate::native_path)
            .transpose()?
            .map(|p| p.into_os_string());
        let patterns = match self.extra.order_file.as_ref().or(configured.as_ref()) {
            Some(name) if name != "/dev/null" => {
                rgit_core::diff_options::DiffOrder::load(&directory.join(name)).map_err(|e| {
                    format!("failed to read orderfile '{}': {e}", name.to_string_lossy())
                })?
            }
            _ => Vec::new(),
        };
        request.order.patterns = &patterns;
        if request.content.algorithm.is_none() {
            request.content.algorithm =
                crate::external_git::setting(&settings, b"diff", None, b"algorithm")
                    .and_then(|s| s.entry.value.as_deref())
                    .map(DiffAlgorithm::parse)
                    .transpose()?;
        }
        let external = !self.drivers.no_ext_diff && (style == HistoryDiff::Patch || also_patch);
        if external || request.check {
            if external
                && (rgit_core::environment::var_os("GIT_EXTERNAL_DIFF").is_some()
                    || crate::external_git::setting(&settings, b"diff", None, b"external")
                        .is_some())
            {
                return Err("unsupported capability: diff.external or GIT_EXTERNAL_DIFF (use --no-ext-diff)".into());
            }
            if request.check {
                request.whitespace =
                    crate::external_git::setting(&settings, b"core", None, b"whitespace")
                        .map(|setting| {
                            WhitespaceRules::parse(
                                setting.entry.value.as_deref().unwrap_or_default(),
                            )
                        })
                        .transpose()?;
            }
        }
        request.submodule = match (&self.drivers.submodule, &repo) {
            (Some(format), _) => SubmoduleFormat::parse(format.as_bytes())?,
            (None, Some(repo)) => repo.diff_submodule_format()?,
            (None, None) => SubmoduleFormat::Short,
        };
        let (report, hash, patch_report) = if self.selection.no_index {
            let inputs = self
                .selection
                .revisions
                .iter()
                .chain(&self.selection.paths)
                .collect::<Vec<_>>();
            let [left, right] = inputs.as_slice() else {
                return Err("diff --no-index requires two paths".into());
            };
            let (left, right) = if self.extra.reverse {
                (right, left)
            } else {
                (left, right)
            };
            let hash = repo
                .as_ref()
                .map_or(HashKind::Sha1, Repository::object_hash);
            let compare = |req: &DiffRequest<'_>| {
                let (left, right) = (Path::new(left), Path::new(right));
                match &repo {
                    Some(repo) => repo.diff_no_index(directory, left, right, req),
                    None => diff_no_index_with_hash(directory, left, right, req, hash),
                }
            };
            match compare(&request) {
                Ok(report) => (
                    report,
                    hash,
                    also_patch
                        .then(|| {
                            compare(&DiffRequest {
                                style: HistoryDiff::Patch,
                                ..request
                            })
                        })
                        .transpose()?,
                ),
                Err(rgit_core::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                    diagnostic!("error: {err}");
                    return Ok(1);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            let repo = repo.as_ref().ok_or("diff requires a repository")?;
            let mut revisions = self.selection.revisions.as_slice();
            let mut path_args = self.selection.paths.as_slice();
            if !self.path_separator {
                let count = crate::query_cli::revision_count(
                    repo,
                    directory,
                    revisions,
                    crate::query_cli::BareRange::CheckAmbiguity,
                )?;
                (revisions, path_args) = revisions.split_at(count);
            } else if revisions.len() == 1
                && revisions[0] == ".."
                && path_args.is_empty()
                && repo.work_dir() == Some(directory)
            {
                diagnostic!(
                    "warning: Not a git repository. Use --no-index to compare two paths outside a working tree"
                );
                return Ok(129);
            }
            let paths = investigation::pathspecs(repo, directory, path_args)?;
            let range = revisions
                .iter()
                .map(|operand| os_bytes(operand))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .find_map(|operand| DiffRange::parse(operand).map(|range| (operand, range)));
            let base;
            let source = if self.extra.merge_base {
                if range.is_some() {
                    return Err("--merge-base does not work with ranges".into());
                }
                let [left, ..] = revisions else {
                    return Ok(129);
                };
                if revisions.len() > 2 || self.selection.cached && revisions.len() > 1 {
                    return Ok(129);
                }
                let right = revisions
                    .get(1)
                    .map(|s| os_bytes(s))
                    .transpose()?
                    .unwrap_or(BStr::new(b"HEAD"));
                base = merge_base(repo, os_bytes(left)?, right)?;
                let base = BStr::new(base.as_bytes());
                if revisions.len() == 2 {
                    DiffSource::Trees(base, right)
                } else if self.selection.cached {
                    DiffSource::TreeToIndex(base)
                } else {
                    DiffSource::TreeToWorktree(base)
                }
            } else if let Some((operand, range)) = range {
                match repo.diff_range(range)? {
                    DiffRangeEndpoints::MissingRevision if self.path_separator => {
                        return Err(format!("bad revision '{operand}'").into());
                    }
                    DiffRangeEndpoints::MissingRevision => {
                        return Err(format!(
                            "ambiguous argument '{operand}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
                        ).into());
                    }
                    DiffRangeEndpoints::InvalidSymmetric(objects) => {
                        for (id, kind) in objects {
                            diagnostic!("error: object {id} is a {kind}, not a commit");
                        }
                        return Err(
                            format!("Invalid symmetric difference expression {operand}").into()
                        );
                    }
                    DiffRangeEndpoints::NoMergeBase => {
                        return Err(format!("{operand}: no merge base").into());
                    }
                    DiffRangeEndpoints::Pair {
                        left,
                        right,
                        multiple_bases,
                    } => {
                        if self.selection.cached || revisions.len() != 1 {
                            diagnostic!(
                                "usage: rgit diff [<options>] <commit>..<commit> [--] [<path>...]"
                            );
                            diagnostic!(
                                "   or: rgit diff [<options>] <commit>...<commit> [--] [<path>...]"
                            );
                            return Ok(129);
                        }
                        if multiple_bases {
                            diagnostic!("warning: {operand}: multiple merge bases, using {left}");
                        }
                        DiffSource::TreesById(left, right)
                    }
                }
            } else {
                if let Some(code) =
                    self.combined_revisions(repo, directory, revisions, path_args, &request, out)?
                {
                    return Ok(code);
                }
                match (self.selection.cached, revisions) {
                    (false, []) => DiffSource::IndexToWorktree,
                    (true, []) => DiffSource::HeadToIndex,
                    (true, [rev]) => DiffSource::TreeToIndex(os_bytes(rev)?),
                    (false, [rev]) => DiffSource::TreeToWorktree(os_bytes(rev)?),
                    (false, [left, right]) => DiffSource::Trees(os_bytes(left)?, os_bytes(right)?),
                    _ => return Err("diff --cached accepts at most one revision".into()),
                }
            };
            // A single tree (including implicit HEAD for --cached) uses
            // diff-index, which rejects a count other than its -1 sentinel.
            if self
                .history
                .and_then(|h| h.limits.max_count)
                .is_some_and(|n| n != -1)
                && matches!(
                    source,
                    DiffSource::HeadToIndex
                        | DiffSource::TreeToIndex(_)
                        | DiffSource::TreeToWorktree(_)
                )
            {
                diagnostic!("usage: rgit diff [<options>] [<commit>] [--] [<path>...]");
                return Ok(129);
            }
            let source = if self.extra.reverse {
                match source {
                    DiffSource::Trees(a, b) => DiffSource::Trees(b, a),
                    DiffSource::TreesById(a, b) => DiffSource::TreesById(b, a),
                    _ => {
                        return Err(
                            "unsupported capability: -R for index and worktree diffs".into()
                        );
                    }
                }
            } else {
                source
            };
            request.content.prefixes = prefixes(Some(source))?;
            let depth = self.extra.max_depth.filter(|&d| d >= 0);
            if depth.is_some()
                || (request.pickaxe.object.is_some()
                    && matches!(source, DiffSource::Trees(..) | DiffSource::TreesById(..))
                    && (self.output.name_only || self.output.name_status))
            {
                return self.tree_listing(repo, source, &paths, depth.unwrap_or(-1), &request, out);
            }
            // Tree pairs already carry both identities. A pure file count
            // needs classification, but no per-pair line or byte statistics.
            if matches!(source, DiffSource::Trees(..) | DiffSource::TreesById(..))
                && style == HistoryDiff::Stat
                && dirstat
                    .as_ref()
                    .is_some_and(|d| d.mode == DirstatMode::Files)
                && !self.summaries.show_stat()
                && !self.summaries.numstat
                && !self.summaries.shortstat
            {
                request.style = HistoryDiff::Dirstat {
                    mode: DirstatMode::Files,
                    stat: false,
                    patch: false,
                };
                request.raw |= self.summaries.summary;
            }
            let report = match repo.diff_report(source, &paths, &request) {
                Ok(report) => report,
                Err(rgit_core::Error::UnsupportedCapability("combined conflict patches"))
                    if summaries
                        && !self.output.raw
                        && !self.output.name_only
                        && !self.output.name_status
                        && !self.output.check =>
                {
                    let stats = repo.unmerged_diff_stats(source, &paths, &request)?;
                    let patch_report = also_patch
                        .then(|| {
                            repo.diff_report(
                                source,
                                &paths,
                                &DiffRequest {
                                    style: HistoryDiff::Patch,
                                    ..request
                                },
                            )
                        })
                        .transpose()?;
                    if !self.output.quiet {
                        self.print_unmerged_stats(&stats, out)?;
                        if let Some(patch) = patch_report.as_ref()
                            && !patch.diff.patch.is_empty()
                        {
                            out.write_all(b"\n")?;
                            out.write_all(&patch.diff.patch)?;
                        }
                    }
                    out.flush()?;
                    return Ok(u8::from(
                        (self.output.quiet || self.output.exit_code) && stats.different,
                    ));
                }
                Err(error) => return Err(error.into()),
            };
            let patch_report = also_patch
                .then(|| {
                    repo.diff_report(
                        source,
                        &paths,
                        &DiffRequest {
                            style: HistoryDiff::Patch,
                            ..request
                        },
                    )
                })
                .transpose()?;
            (report, repo.object_hash(), patch_report)
        };
        let highlight = self
            .extra
            .ws_error_highlight
            .as_ref()
            .map(|s| s.as_bytes())
            .or_else(|| {
                crate::external_git::setting(&settings, b"diff", None, b"wserrorhighlight")
                    .and_then(|s| s.entry.value.as_deref())
            })
            .unwrap_or(b"default");
        let mut mask = 0;
        for kind in highlight.split(|b| *b == b',') {
            match kind {
                b"default" => mask = 1,
                b"none" => mask = 0,
                b"all" => mask = 7,
                b"new" => mask |= 1,
                b"old" => mask |= 2,
                b"context" => mask |= 4,
                _ => {
                    diagnostic!("error: unknown value after ws-error-highlight=");
                    return Ok(129);
                }
            }
        }
        let moved = match self.color_moved(&settings) {
            Ok(moved) => moved,
            Err(error) => {
                diagnostic!("error: {error}");
                return Ok(129);
            }
        };
        let rules = crate::external_git::setting(&settings, b"core", None, b"whitespace")
            .map(|setting| {
                let spec = setting.entry.value.as_deref().unwrap_or_default();
                for width in WhitespaceRules::ignored_tab_widths(spec) {
                    diagnostic!(
                        "warning: tabwidth {} out of range",
                        String::from_utf8_lossy(width)
                    );
                }
                WhitespaceRules::parse(spec)
            })
            .transpose()?
            .unwrap_or_default();
        let moved_ws = match self.color_moved_ws(&settings) {
            Ok(ws) => ws,
            Err(error) => {
                diagnostic!("error: {error}");
                return Ok(129);
            }
        };
        let palette = MovedPalette::from_settings(&settings);
        for (path, reason) in &report.conversion_warnings {
            crate::line_ending_warning(path, reason);
        }
        if !self.output.quiet {
            warn_rename_limit(rgit_core::RenameWarning {
                needed: report.needed_rename_limit,
                modified_only: report.copies_from_modified_only,
                ..Default::default()
            });
            // Statistics are colored whether or not a patch follows.
            let enabled = (!self.output.nul || word_diff.is_some())
                && (colors.force
                    || colors
                        .color
                        .mode_from_settings(b"diff", &settings)?
                        .enabled());
            let color = enabled
                && word_diff.is_none()
                && (!report.diff.patch.is_empty()
                    || patch_report
                        .as_ref()
                        .is_some_and(|p| !p.diff.patch.is_empty()));
            let moved = PatchColor {
                mode: if color { moved } else { ColorMoved::No },
                ws: moved_ws,
                mask,
                rules,
                palette,
            };
            self.print(&report, (hash, abbrev), repo.as_ref(), out, enabled, &moved)?;
            let patch = match &patch_report {
                Some(patch) => Some(patch.diff.patch.as_slice()),
                None if !summaries && report.diff.stats.is_empty() => {
                    word_diff.is_some().then_some(report.diff.patch.as_slice())
                }
                None => None,
            };
            if summaries && let Some(dirstat) = &dirstat {
                dirstat.write(out, &report)?;
            }
            if self.summaries.summary {
                write_summary(out, &report.raw)?;
            }
            if let Some(patch) = patch.filter(|patch| !patch.is_empty()) {
                if summaries || self.output.raw {
                    // The line terminator separates the patch, as in Git.
                    out.write_all(if self.output.nul { b"\0" } else { b"\n" })?;
                }
                match word_diff {
                    Some(mode) => render_word_diff(
                        out,
                        patch_report.as_ref().unwrap_or(&report),
                        mode,
                        request.content.algorithm,
                        enabled,
                        colors.regex.as_deref(),
                    )?,
                    None if color => colored_patch(out, patch, &moved)?,
                    None => out.write_all(patch)?,
                }
            }
        }
        out.flush()?;
        // Summary-only output reports metadata without setting Git's
        // change bit. Quiet, statistics and patch output do set it.
        let summary_only = self.summaries.summary
            && !self.summaries.show_stat()
            && !self.summaries.shortstat
            && !self.summaries.numstat
            && !self.summaries.patch
            && self.summaries.dirstat.is_empty()
            && !self.output.raw;
        Ok(u8::from(
            (self.output.quiet
                || self.output.exit_code && !summary_only
                || self.selection.no_index)
                && report.different,
        ) | if self.output.check && !report.issues.is_empty() {
            2
        } else {
            0
        })
    }

    fn tree_listing(
        &self,
        repo: &Repository,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        depth: i32,
        request: &DiffRequest<'_>,
        out: &mut impl Write,
    ) -> Result<u8> {
        use rgit_core::diff_plumbing::{TreeDiffInput, TreeDiffOptions};
        let (a, b);
        let input = match source {
            DiffSource::Trees(l, r) => TreeDiffInput::Trees(l, r),
            DiffSource::TreesById(l, r) => {
                a = l.to_string();
                b = r.to_string();
                TreeDiffInput::Trees(BStr::new(a.as_bytes()), BStr::new(b.as_bytes()))
            }
            DiffSource::TreeToIndex(_)
            | DiffSource::HeadToIndex
            | DiffSource::TreeToWorktree(_) => {
                return Err("max-depth is not supported for index diffs".into());
            }
            _ => return Err("max-depth is not supported for worktree diffs".into()),
        };
        if !self.output.name_only && !self.output.name_status {
            return Err("unsupported capability: --max-depth requires name output".into());
        }
        let rows = repo
            .diff_tree(
                input,
                &TreeDiffOptions {
                    recursive: true,
                    max_depth: crate::tree_plumbing_cli::depth_limit(depth, paths)?,
                    find_object: request.pickaxe.object,
                    show_trees: request.pickaxe.object.is_some(),
                    renames: request.renames.filter(|_| request.pickaxe.object.is_some()),
                    similarity: request.similarity,
                    paths,
                    ..Default::default()
                },
            )?
            .rows;
        if !self.output.quiet {
            for row in &rows {
                if self.output.name_status {
                    status(out, row.status, row.similarity, self.output.nul)?;
                    if let Some(from) = &row.from {
                        path_field(out, from, self.output.nul)?;
                    }
                }
                write_entry_path(out, &row.path, self.output.nul, false)?;
            }
        }
        Ok(u8::from(
            !rows.is_empty() && (self.output.quiet || self.output.exit_code),
        ))
    }

    /// `diff <merge> <parent>...` and `diff <merge>^!` print a combined diff.
    fn combined_revisions(
        &self,
        repo: &Repository,
        directory: &Path,
        revisions: &[OsString],
        path_args: &[OsString],
        request: &DiffRequest<'_>,
        out: &mut impl Write,
    ) -> Result<Option<u8>> {
        let mut revisions: Vec<Vec<u8>> = revisions
            .iter()
            .map(|revision| os_bytes(revision).map(|bytes| bytes.to_vec()))
            .collect::<Result<Vec<_>>>()?;
        if let [single] = revisions.as_slice()
            && let Some(merge) = single.strip_suffix(b"^!")
        {
            let parents = repo.commit_parents(BStr::new(merge))?;
            if parents.len() < 2 {
                return Ok(None);
            }
            revisions = std::iter::once(merge.to_vec())
                .chain(parents.iter().map(|id| id.to_string().into_bytes()))
                .collect();
        }
        if revisions.len() < 3 || self.selection.cached {
            return Ok(None);
        }
        let stat_only =
            self.summaries.show_stat() || self.summaries.numstat || self.summaries.shortstat;
        if !self.output.name_only
            && !self.output.name_status
            && !stat_only
            && request.style != HistoryDiff::Patch
        {
            return Err("combined diffs support patch output only".into());
        }
        let paths = investigation::paths(repo, directory, path_args)?;
        let parents = revisions[1..]
            .iter()
            .map(|revision| BStr::new(revision.as_slice()))
            .collect::<Vec<_>>();
        if self.output.name_only || self.output.name_status {
            let mut rows = repo.combined_paths(BStr::new(&revisions[0]), &parents, &paths)?;
            request.order.apply(&mut rows, |r| &r.0)?;
            for (path, codes) in rows {
                if self.output.name_status {
                    out.write_all(&codes)?;
                    out.write_all(if self.output.nul { b"\0" } else { b"\t" })?;
                }
                write_entry_path(out, &path, self.output.nul, false)?;
            }
            return Ok(Some(0));
        }
        if stat_only {
            // Compact annotations require the actual mode pairs, including
            // paths the merge took unchanged from another parent.
            let compact = self
                .summaries
                .compact_summary
                .then(|| {
                    repo.diff_report(
                        DiffSource::Trees(parents[0], BStr::new(&revisions[0])),
                        &paths,
                        &DiffRequest {
                            style: HistoryDiff::Stat,
                            ..*request
                        },
                    )
                })
                .transpose()?;
            let combined;
            let stats = if let Some(report) = &compact {
                &report.diff.stats
            } else {
                combined = repo.combined_tree_stats(
                    BStr::new(revisions[0].as_slice()),
                    &parents,
                    &paths,
                    &request.content,
                )?;
                &combined
            };
            let different = !stats.is_empty();
            if !self.output.quiet {
                if self.summaries.numstat {
                    for stat in stats {
                        pretty::numstat_counts(out, stat)?;
                        if self.output.nul {
                            write_entry_path(out, &stat.path, true, false)?;
                        } else {
                            pretty::stat_path(out, stat.from.as_deref(), &stat.path)?;
                            out.write_all(b"\n")?;
                        }
                    }
                }
                if let Some(report) = &compact {
                    let colors = &self.output.colors;
                    let color = !self.output.nul
                        && (colors.force
                            || colors
                                .color
                                .mode_from_settings(
                                    b"diff",
                                    request.content.config_settings.unwrap_or_default(),
                                )?
                                .enabled());
                    compact_stat(out, report, color, self.stat_limits()?)?;
                } else if self.summaries.show_stat() {
                    let limits = self.stat_limits()?;
                    pretty::diff_stat(
                        out,
                        &rgit_core::log_show::CommitDiff {
                            stats: stats.clone(),
                            ..Default::default()
                        },
                        false,
                        limits,
                    )?;
                }
                if self.summaries.shortstat {
                    pretty::shortstat(out, stats)?;
                }
                if self.summaries.patch {
                    let patch = repo.combined_tree_diff(
                        BStr::new(revisions[0].as_slice()),
                        &parents,
                        &paths,
                        !self.merges.combined || self.merges.cc,
                        &request.content,
                    )?;
                    if !patch.is_empty() {
                        out.write_all(b"\n")?;
                        out.write_all(&patch)?;
                    }
                }
            }
            out.flush()?;
            return Ok(Some(u8::from(
                (self.output.quiet || self.output.exit_code) && different,
            )));
        }
        let patch = repo.combined_tree_diff(
            BStr::new(revisions[0].as_slice()),
            &parents,
            &paths,
            !self.merges.combined || self.merges.cc,
            &request.content,
        )?;
        out.write_all(&patch)?;
        out.flush()?;
        Ok(Some(u8::from(
            (self.output.quiet || self.output.exit_code) && !patch.is_empty(),
        )))
    }

    fn stat_limits(&self) -> Result<pretty::StatLimits> {
        let params = self
            .summaries
            .stat
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(|v| {
                if v.is_empty() {
                    Ok(None)
                } else {
                    v.parse::<usize>().map(Some)
                }
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if params.len() > 3 {
            return Err("invalid --stat parameters".into());
        }
        Ok(pretty::StatLimits {
            width: self.summaries.stat_width.or(params[0]),
            name: self
                .summaries
                .stat_name_width
                .or(params.get(1).copied().flatten()),
            graph: self.summaries.stat_graph_width,
            count: self
                .summaries
                .stat_count
                .or(params.get(2).copied().flatten()),
        })
    }

    fn print_unmerged_stats(
        &self,
        stats: &rgit_core::combined_diff::UnmergedDiffStats,
        out: &mut impl Write,
    ) -> Result<()> {
        if stats.rows.is_empty() {
            return Ok(());
        }
        if self.summaries.numstat {
            for row in &stats.rows {
                if row.unmerged {
                    out.write_all(b"0\t0\t")?;
                    if self.output.nul {
                        write_entry_path(out, &row.path, true, false)?;
                    } else {
                        pretty::stat_path(out, None, &row.path)?;
                        out.write_all(b"\n")?;
                    }
                } else if let Some(stat) = &row.stat {
                    pretty::numstat_counts(out, stat)?;
                    if self.output.nul {
                        write_entry_path(out, &stat.path, true, false)?;
                    } else {
                        pretty::stat_path(out, stat.from.as_deref(), &stat.path)?;
                        out.write_all(b"\n")?;
                    }
                }
            }
        }
        let regular: Vec<rgit_core::log_show::FileStat> = stats
            .rows
            .iter()
            .filter_map(|row| (!row.unmerged).then(|| row.stat.clone()).flatten())
            .collect();
        if self.summaries.show_stat() {
            let mut display_paths = Vec::with_capacity(stats.rows.len());
            for row in &stats.rows {
                let mut rendered = Vec::new();
                pretty::stat_path(&mut rendered, row.from.as_deref(), &row.path)?;
                display_paths.push(rendered);
            }
            let max_name = display_paths.iter().map(Vec::len).max().unwrap_or(0);
            let max_change = regular
                .iter()
                .map(|row| row.insertions + row.deletions)
                .max()
                .unwrap_or(0);
            let count_width = max_change.to_string().len();
            let graph_width = 80usize.saturating_sub(max_name + count_width + 6).max(1);
            for (row, name) in stats.rows.iter().zip(&display_paths) {
                out.write_all(b" ")?;
                out.write_all(name)?;
                for _ in 0..max_name.saturating_sub(name.len()) {
                    out.write_all(b" ")?;
                }
                if row.unmerged {
                    out.write_all(b" | Unmerged\n")?;
                } else if let Some(stat) = &row.stat {
                    if let Some((old_size, new_size)) = stat.binary_sizes {
                        writeln!(out, " | Bin {old_size} -> {new_size} bytes")?;
                    } else {
                        let total = stat.insertions + stat.deletions;
                        write!(out, " | {total:>count_width$}")?;
                        if total > 0 {
                            let scale = total.min(graph_width);
                            let (plus, minus) = if total <= graph_width {
                                (stat.insertions, stat.deletions)
                            } else {
                                let p = (stat.insertions * scale) / total;
                                let m = scale - p;
                                (p, m)
                            };
                            write!(out, " {}{}", "+".repeat(plus), "-".repeat(minus))?;
                        }
                        out.write_all(b"\n")?;
                    }
                }
            }
            if regular.is_empty() {
                writeln!(out, " 0 files changed")?;
            } else {
                pretty::shortstat(out, &regular)?;
            }
        }
        if self.summaries.shortstat {
            if regular.is_empty() {
                writeln!(out, " 0 files changed")?;
            } else {
                pretty::shortstat(out, &regular)?;
            }
        }
        Ok(())
    }

    fn color_moved_ws(
        &self,
        settings: &[rgit_core::store::config_stack::Setting],
    ) -> Result<ColorMovedWs> {
        if self.output.no_color_moved_ws {
            return Ok(ColorMovedWs::default());
        }
        if let Some(ws) = &self.output.color_moved_ws {
            return Ok(ColorMovedWs::parse(ws.as_bytes())?);
        }
        Ok(
            match crate::external_git::setting(settings, b"diff", None, b"colormovedws") {
                Some(setting) => {
                    ColorMovedWs::parse(setting.entry.value.as_deref().unwrap_or(b"no"))?
                }
                None => ColorMovedWs::default(),
            },
        )
    }

    fn color_moved(
        &self,
        settings: &[rgit_core::store::config_stack::Setting],
    ) -> Result<ColorMoved> {
        if self.output.no_color_moved {
            return Ok(ColorMoved::No);
        }
        if let Some(mode) = &self.output.color_moved {
            return Ok(ColorMoved::parse(mode.as_bytes())?);
        }
        Ok(
            match crate::external_git::setting(settings, b"diff", None, b"colormoved") {
                Some(setting) => {
                    ColorMoved::parse(setting.entry.value.as_deref().unwrap_or(b"true"))?
                }
                None => ColorMoved::No,
            },
        )
    }

    fn print(
        &self,
        report: &DiffReport,
        (hash, abbrev): (HashKind, Option<usize>),
        repo: Option<&Repository>,
        out: &mut impl Write,
        color: bool,
        moved: &PatchColor,
    ) -> Result<()> {
        if self.output.check {
            return print_issues(out, report);
        }
        if self.output.name_only || self.output.name_status && !self.selection.no_index {
            write_names(
                out,
                &report.entries,
                self.output.name_status,
                self.output.nul,
            )?;
        }
        if self.output.raw || self.output.name_status && self.selection.no_index {
            write_raw(
                out,
                &report.raw,
                (hash, abbrev),
                repo,
                self.output.raw,
                self.selection.no_index,
                self.output.nul,
            )?;
        }
        if self.summaries.numstat {
            for row in &report.raw {
                self.print_numstat(row, out)?;
            }
        }
        let word_diff = self.output.colors.mode.is_some();
        if self.summaries.show_stat()
            || (!self.summaries.shortstat
                && !self.summaries.numstat
                && !self.summaries.summary
                && self.summaries.dirstat.is_empty()
                && !word_diff)
        {
            if self.summaries.compact_summary {
                compact_stat(out, report, color, self.stat_limits()?)?;
            } else if color && !report.diff.patch.is_empty() {
                colored_patch(out, &report.diff.patch, moved)?;
                pretty::diff_colored(
                    out,
                    &rgit_core::log_show::CommitDiff {
                        stats: report.diff.stats.clone(),
                        ..Default::default()
                    },
                    color,
                )?;
            } else {
                let limits = self.stat_limits()?;
                pretty::diff_stat(out, &report.diff, color, limits)?;
            }
        }
        if self.summaries.shortstat {
            pretty::shortstat(out, &report.diff.stats)?;
        }
        Ok(())
    }

    fn print_numstat(&self, row: &RawDiff, out: &mut impl Write) -> Result<()> {
        let Some(stat) = &row.stat else { return Ok(()) };
        pretty::numstat_counts(out, stat)?;
        if self.output.nul
            && let Some(other) = &row.from
        {
            out.write_all(b"\0")?;
            let (old, new) = if self.selection.no_index && matches!(row.status, b'M' | b'D' | b'T')
            {
                (&row.path, other)
            } else {
                (other, &row.path)
            };
            write_entry_path(out, old, true, false)?;
            write_entry_path(out, new, true, false)?;
        } else if self.output.nul {
            write_entry_path(out, &stat.path, true, false)?;
        } else {
            pretty::stat_path(out, stat.from.as_deref(), &stat.path)?;
            // Only a rename/copy uses the prepared display label here.
            if self.summaries.compact_summary && stat.from.is_some() {
                out.write_all(row.compact_summary())?;
            }
            out.write_all(b"\n")?;
        }
        Ok(())
    }
}

pub(crate) fn write_names(
    out: &mut impl Write,
    entries: &[rgit_core::DiffChange],
    name_status: bool,
    nul: bool,
) -> Result<()> {
    for entry in entries {
        if name_status {
            status(
                out,
                entry.code,
                entry
                    .rename
                    .as_ref()
                    .map(|rename| rename.score)
                    .or(entry.dissimilarity),
                nul,
            )?;
            if let Some(rename) = &entry.rename {
                path_field(out, &rename.from, nul)?;
            }
        }
        write_entry_path(out, &entry.path, nul, false)?;
    }
    Ok(())
}

pub(crate) fn write_raw(
    out: &mut impl Write,
    rows: &[RawDiff],
    (hash, abbrev): (HashKind, Option<usize>),
    repo: Option<&Repository>,
    raw: bool,
    no_index: bool,
    nul: bool,
) -> Result<()> {
    let mut ids = repo
        .filter(|_| raw)
        .map(|repo| repo.abbreviations(abbrev))
        .transpose()?;
    for row in rows {
        if raw {
            let endpoint = |pair: Option<rgit_core::diff_plumbing::DiffEndpoint>| {
                pair.map_or((0, ObjectId::null(hash)), |version| {
                    (version.mode, version.id)
                })
            };
            let ((old_mode, old), (new_mode, new)) = (endpoint(row.old), endpoint(row.new));
            let mut id = |oid: ObjectId| -> Result<String> {
                if let Some(ids) = &mut ids {
                    return Ok(ids.diff_id(oid)?);
                }
                let full = oid.to_string();
                Ok(full[..abbrev.unwrap_or(7).clamp(4, full.len())].to_owned())
            };
            write!(
                out,
                ":{old_mode:06o} {new_mode:06o} {} {} ",
                id(old)?,
                id(new)?
            )?;
        }
        status(out, row.status, row.similarity, nul)?;
        if (!no_index || matches!(row.status, b'R' | b'C'))
            && let Some(from) = &row.from
        {
            path_field(out, from, nul)?;
        }
        write_entry_path(out, &row.path, nul, false)?;
    }
    Ok(())
}

/// Compact labels follow the quoted or collapsed path. Include them in
/// the width calculation and truncate the whole label as one column.
pub(crate) fn compact_stat(
    out: &mut impl Write,
    report: &DiffReport,
    color: bool,
    limits: pretty::StatLimits,
) -> Result<()> {
    let stats = &report.diff.stats;
    let count = limits.count.filter(|&c| c != 0).unwrap_or(stats.len());
    let mut names = Vec::new();
    let (mut digits, mut longest, mut binary) = (1, 0, 0);
    for (row, stat) in report
        .raw
        .iter()
        .filter_map(|row| Some((row, row.stat.as_ref()?)))
        .take(count)
    {
        let mut name = Vec::new();
        pretty::stat_path(&mut name, stat.from.as_deref(), &stat.path)?;
        name.extend_from_slice(row.compact_summary());
        names.push(name);
        if let Some((old, new)) = stat.binary_sizes {
            digits = digits.max(3);
            if !stat.unchanged_binary {
                binary = binary.max(format!("{old} -> {new} bytes").len());
            }
        } else {
            longest = longest.max(stat.insertions + stat.deletions);
        }
    }
    digits = digits.max(longest.to_string().len());
    let width = limits
        .width
        .filter(|&n| n > 0)
        .unwrap_or(80)
        .max(digits + 22);
    let available = width - digits - 6;
    let requested = names
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .min(limits.name.filter(|&n| n > 0).unwrap_or(usize::MAX));
    let preferred = width - width.saturating_mul(3) / 8;
    let limit = limits.graph.filter(|&n| n > 0).unwrap_or(usize::MAX);
    let graph = longest.max(binary).min(limit);
    let name_width = if graph <= available.saturating_sub(requested.min(preferred)) {
        requested.min(available - graph)
    } else {
        requested.min(preferred).min(available - graph.min(6))
    };
    let cap = (available - name_width).min(limit);
    let scale = |lines: usize| {
        if longest <= cap || lines == 0 {
            lines
        } else {
            1 + lines.saturating_mul(cap - 1) / longest
        }
    };
    for (name, stat) in names.iter().zip(stats) {
        out.write_all(b" ")?;
        let used = if name.len() > name_width {
            out.write_all(b"...")?;
            let tail = &name[name.len() - name_width.saturating_sub(3)..];
            let suffix = tail
                .iter()
                .position(|&b| b == b'/')
                .map_or(tail, |i| &tail[i..]);
            out.write_all(suffix)?;
            3 + suffix.len()
        } else {
            out.write_all(name)?;
            name.len()
        };
        write!(
            out,
            "{:width$} | ",
            "",
            width = name_width.saturating_sub(used)
        )?;
        let red = color.then_some(b"\x1b[31m".as_slice());
        let green = color.then_some(b"\x1b[32m".as_slice());
        if let Some((old, new)) = stat.binary_sizes {
            write!(out, "{:>digits$}", "Bin")?;
            if !stat.unchanged_binary {
                out.write_all(b" ")?;
                crate::terminal::paint(out, red, old.to_string().as_bytes())?;
                out.write_all(b" -> ")?;
                crate::terminal::paint(out, green, new.to_string().as_bytes())?;
                out.write_all(b" bytes")?;
            }
        } else {
            let total = stat.insertions + stat.deletions;
            write!(out, "{total:>digits$}")?;
            if total != 0 {
                out.write_all(b" ")?;
                let smaller = scale(stat.insertions.min(stat.deletions));
                let larger = scale(total).saturating_sub(smaller).max(1);
                let (plus, minus) = if stat.insertions >= stat.deletions {
                    (larger, smaller)
                } else {
                    (smaller, larger)
                };
                if plus != 0 {
                    crate::terminal::paint(out, green, &vec![b'+'; plus])?;
                }
                if minus != 0 {
                    crate::terminal::paint(out, red, &vec![b'-'; minus])?;
                }
            }
        }
        writeln!(out)?;
    }
    if stats.len() > count {
        writeln!(out, " ...")?;
    }
    pretty::shortstat(out, stats)
}

/// Resolved ANSI styles for the 8 `color.diff.*Moved*` config slots.
#[derive(Clone, Default)]
struct MovedPalette {
    old_moved: Option<Vec<u8>>,
    new_moved: Option<Vec<u8>>,
    old_moved_alt: Option<Vec<u8>>,
    new_moved_alt: Option<Vec<u8>>,
    old_moved_dimmed: Option<Vec<u8>>,
    new_moved_dimmed: Option<Vec<u8>>,
    old_moved_alt_dimmed: Option<Vec<u8>>,
    new_moved_alt_dimmed: Option<Vec<u8>>,
}

impl MovedPalette {
    fn from_settings(settings: &[rgit_core::store::config_stack::Setting]) -> Self {
        let slot = |name: &[u8]| {
            crate::external_git::setting(settings, b"color", Some(b"diff"), name)
                .and_then(|s| s.entry.value.as_deref())
                .and_then(rgit_core::store::config_query::color)
        };
        Self {
            old_moved: slot(b"oldmoved"),
            new_moved: slot(b"newmoved"),
            old_moved_alt: slot(b"oldmovedalternative"),
            new_moved_alt: slot(b"newmovedalternative"),
            old_moved_dimmed: slot(b"oldmoveddimmed"),
            new_moved_dimmed: slot(b"newmoveddimmed"),
            old_moved_alt_dimmed: slot(b"oldmovedalternativedimmed"),
            new_moved_alt_dimmed: slot(b"newmovedalternativedimmed"),
        }
    }

    fn style(&self, moved: rgit_core::diff_options::moved::MovedLine) -> &[u8] {
        let configured = match (moved.added, moved.alternative, moved.dimmed) {
            (false, false, false) => self.old_moved.as_deref(),
            (true, false, false) => self.new_moved.as_deref(),
            (false, true, false) => self.old_moved_alt.as_deref(),
            (true, true, false) => self.new_moved_alt.as_deref(),
            (false, false, true) => self.old_moved_dimmed.as_deref(),
            (true, false, true) => self.new_moved_dimmed.as_deref(),
            (false, true, true) => self.old_moved_alt_dimmed.as_deref(),
            (true, true, true) => self.new_moved_alt_dimmed.as_deref(),
        };
        configured.unwrap_or_else(|| crate::terminal::moved_color(moved))
    }
}

/// Git resets the fragment color before a function name and paints the
/// addition sign separately from the added text. Keep metadata and moved
/// lines on the shared renderer.
struct PatchColor {
    mode: ColorMoved,
    ws: ColorMovedWs,
    mask: u8,
    rules: WhitespaceRules,
    palette: MovedPalette,
}

pub(crate) fn history_patch(out: &mut impl Write, patch: &[u8], mode: ColorMoved) -> Result<()> {
    colored_patch(
        out,
        patch,
        &PatchColor {
            mode,
            ws: ColorMovedWs::default(),
            mask: 1,
            rules: WhitespaceRules::default(),
            palette: MovedPalette::default(),
        },
    )
}

fn colored_patch(out: &mut impl Write, patch: &[u8], moved: &PatchColor) -> Result<()> {
    let colors = rgit_core::diff_options::moved::classify_with_ws(patch, moved.mode, moved.ws);
    let mut in_hunk = false;
    let mut start = 0;
    let mut end = 0;
    for (line, style) in patch.split_inclusive(|&byte| byte == b'\n').zip(colors) {
        let offset = end;
        end += line.len();
        if line.starts_with(b"diff ") {
            in_hunk = false;
        }
        let header = line.starts_with(b"@@ ");
        if !in_hunk && !header {
            continue;
        }
        if !in_hunk {
            crate::terminal::patch(out, &patch[start..offset])?;
        }
        start = end;
        in_hunk = true;
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        if header {
            let end = content
                .windows(3)
                .position(|w| w == b" @@")
                .map_or(content.len(), |i| i + 3);
            crate::terminal::paint(out, Some(b"\x1b[36m"), &content[..end])?;
            if let Some(title) = content[end..].strip_prefix(b" ") {
                out.write_all(b" \x1b[m")?;
                out.write_all(title)?;
                out.write_all(b"\x1b[m")?;
            }
        } else if let Some((&prefix, body)) = content.split_first() {
            let (bit, normal): (_, &[u8]) = match prefix {
                b'+' => (1, b"\x1b[32m"),
                b'-' => (2, b"\x1b[31m"),
                _ => (4, b""),
            };
            let color = style.map_or(normal, |m| moved.palette.style(m));
            let paint = |out: &mut dyn Write, text: &[u8]| -> io::Result<()> {
                out.write_all(color)?;
                out.write_all(text)?;
                out.write_all(b"\x1b[m")
            };
            if moved.mask & bit == 0 {
                let text = content.strip_suffix(b"\r").unwrap_or(content);
                paint(out, text)?;
                out.write_all(&content[text.len()..])?;
            } else {
                paint(out, &[prefix])?;
                checked_line(out, body, &moved.rules, color)?;
            }
        }
        out.write_all(&line[content.len()..])?;
    }
    crate::terminal::patch(out, &patch[start..])?;
    Ok(())
}

/// Paint one line's text and mark its whitespace errors where Git marks
/// them. Tabs of the indent stay outside every color.
fn checked_line(
    out: &mut dyn Write,
    body: &[u8],
    rules: &WhitespaceRules,
    color: &[u8],
) -> io::Result<()> {
    let paint = |out: &mut dyn Write, text: &[u8]| -> io::Result<()> {
        out.write_all(color)?;
        out.write_all(text)?;
        out.write_all(b"\x1b[m")
    };
    let error = |out: &mut dyn Write, text: &[u8]| -> io::Result<()> {
        out.write_all(b"\x1b[41m")?;
        out.write_all(text)?;
        out.write_all(b"\x1b[m")
    };
    // An allowed carriage return is not part of the checked text.
    let (body, ending): (_, &[u8]) = match body.split_last() {
        Some((b'\r', rest)) if rules.cr_at_eol => (rest, b"\r"),
        _ => (body, b""),
    };
    // Form feeds and vertical tabs are text to Git.
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\n');
    let text = if rules.blank_at_eol {
        body.len() - body.iter().rev().take_while(|byte| blank(byte)).count()
    } else {
        body.len()
    };
    let mut written = 0;
    let mut at = 0;
    while at < text {
        match body[at] {
            b' ' => {}
            b'\t' if rules.space_before_tab && written < at => {
                error(out, &body[written..at])?;
                out.write_all(b"\t")?;
                written = at + 1;
            }
            b'\t' if rules.tab_in_indent => {
                out.write_all(&body[written..at])?;
                error(out, b"\t")?;
                written = at + 1;
            }
            b'\t' => {
                out.write_all(&body[written..=at])?;
                written = at + 1;
            }
            _ => break,
        }
        at += 1;
    }
    if rules.indent_with_non_tab && at - written >= rules.tab_width {
        error(out, &body[written..at])?;
        written = at;
    }
    if written < text {
        paint(out, &body[written..text])?;
    }
    if text < body.len() {
        error(out, &body[text..])?;
    }
    out.write_all(ending)
}

fn status(out: &mut impl Write, code: u8, score: Option<u8>, nul: bool) -> Result<()> {
    out.write_all(&[code])?;
    if let Some(score) = score {
        write!(out, "{score:03}")?;
    }
    out.write_all(&[if nul { 0 } else { b'\t' }])?;
    Ok(())
}

fn path_field(out: &mut impl Write, path: &[u8], nul: bool) -> Result<()> {
    write_quoted_path(out, path, nul, false)?;
    out.write_all(&[if nul { 0 } else { b'\t' }])?;
    Ok(())
}

fn print_issues(out: &mut impl Write, report: &DiffReport) -> Result<()> {
    for issues in &report.issues {
        for line in &issues.lines {
            if line.errors.contains(&WhitespaceError::Conflict) {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(b"leftover conflict marker\n")?;
            }
            let messages = [
                (WhitespaceError::Trailing, "trailing whitespace"),
                (WhitespaceError::Indent, "space before tab in indent"),
                (WhitespaceError::IndentWithSpaces, "indent with spaces"),
                (WhitespaceError::TabInIndent, "tab in indent"),
            ]
            .into_iter()
            .filter(|(kind, _)| line.errors.contains(kind))
            .map(|(_, message)| message)
            .collect::<Vec<_>>();
            if !messages.is_empty() {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(messages.join(", ").as_bytes())?;
                out.write_all(b".\n")?;
                out.write_all(b"+")?;
                out.write_all(&line.content)?;
                out.write_all(b"\n")?;
            }
            if line.errors.contains(&WhitespaceError::BlankEof) {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(b"new blank line at EOF.\n")?;
            }
        }
    }
    Ok(())
}

fn issue_prefix(out: &mut impl Write, path: &[u8], number: usize) -> Result<()> {
    write_quoted_path(out, path, false, false)?;
    write!(out, ":{number}: ")?;
    Ok(())
}

/// `--summary`: creations, deletions, mode changes, renames and copies.
pub(crate) fn write_summary(out: &mut impl Write, rows: &[RawDiff]) -> Result<()> {
    for row in rows {
        let old_mode = row.old.map(|side| side.mode);
        let new_mode = row.new.map(|side| side.mode);
        match (row.status, &row.from) {
            (b'A', _) => {
                write!(out, " create mode {:06o} ", new_mode.unwrap_or_default())?;
                write_quoted_path(out, &row.path, false, false)?;
                out.write_all(b"\n")?;
            }
            (b'D', _) => {
                write!(out, " delete mode {:06o} ", old_mode.unwrap_or_default())?;
                write_quoted_path(out, &row.path, false, false)?;
                out.write_all(b"\n")?;
            }
            (status @ (b'R' | b'C'), Some(from)) => {
                out.write_all(if status == b'R' {
                    b" rename "
                } else {
                    b" copy "
                })?;
                pretty::stat_path(out, Some(from), &row.path)?;
                writeln!(out, " ({}%)", row.similarity.unwrap_or(100))?;
                if let (Some(old), Some(new)) = (old_mode, new_mode)
                    && old != new
                {
                    writeln!(out, " mode change {old:06o} => {new:06o}")?;
                }
            }
            _ => {
                let rewrite = row.similarity;
                if let Some(score) = rewrite {
                    out.write_all(b" rewrite ")?;
                    write_quoted_path(out, &row.path, false, false)?;
                    writeln!(out, " ({score}%)")?;
                }
                if let (Some(old), Some(new)) = (old_mode, new_mode)
                    && old != new
                {
                    write!(out, " mode change {old:06o} => {new:06o}")?;
                    // A rewrite has just named the path.
                    if rewrite.is_none() {
                        out.write_all(b" ")?;
                        write_quoted_path(out, &row.path, false, false)?;
                    }
                    out.write_all(b"\n")?;
                }
            }
        }
    }
    Ok(())
}

/// `--dirstat[=changes|lines|files|cumulative|noncumulative|<limit>]`.
pub(crate) struct Dirstat {
    mode: DirstatMode,
    cumulative: bool,
    /// Minimum share in permille.
    limit: usize,
}

use rgit_core::log_show::DirstatMode;

impl Dirstat {
    pub(crate) fn parse(spec: &str) -> Result<Self> {
        let mut dirstat = Self {
            mode: DirstatMode::Changes,
            cumulative: false,
            limit: 30,
        };
        for param in spec.split(',').filter(|param| !param.is_empty()) {
            match param {
                "changes" => dirstat.mode = DirstatMode::Changes,
                "lines" => dirstat.mode = DirstatMode::Lines,
                "files" => dirstat.mode = DirstatMode::Files,
                "cumulative" => dirstat.cumulative = true,
                "noncumulative" => dirstat.cumulative = false,
                number => {
                    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
                    let whole: usize = whole
                        .parse()
                        .map_err(|_| format!("invalid --dirstat parameter '{param}'"))?;
                    let tenth = fraction
                        .bytes()
                        .next()
                        .filter(u8::is_ascii_digit)
                        .map_or(0, |digit| usize::from(digit - b'0'));
                    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                        return Err(format!("invalid --dirstat parameter '{param}'").into());
                    }
                    dirstat.limit = whole.saturating_mul(10).saturating_add(tenth);
                }
            }
        }
        Ok(dirstat)
    }

    pub(crate) fn mode(&self) -> DirstatMode {
        self.mode
    }

    pub(crate) fn write(&self, out: &mut impl Write, report: &DiffReport) -> Result<()> {
        self.write_parts(
            out,
            &report.damage,
            report
                .raw
                .iter()
                .filter_map(|row| Some((row.path.as_slice(), row.stat.as_ref()?))),
        )
    }

    pub(crate) fn write_parts<'a>(
        &self,
        out: &mut impl Write,
        damage: &'a [(Vec<u8>, usize)],
        stats: impl Iterator<Item = (&'a [u8], &'a rgit_core::log_show::FileStat)>,
    ) -> Result<()> {
        use std::collections::BTreeMap;
        let entries: Vec<(&[u8], usize)> = match self.mode {
            DirstatMode::Changes => damage
                .iter()
                .map(|(path, damage)| (path.as_slice(), *damage))
                .collect(),
            DirstatMode::Lines => stats
                .map(|(path, stat)| {
                    // Git counts 64 bytes of a binary file as one line.
                    let lines = match stat.binary_sizes {
                        Some(_) if stat.unchanged_binary => 0,
                        Some((old, new)) => old.saturating_add(new).div_ceil(64),
                        None => stat.insertions + stat.deletions,
                    };
                    (path, lines)
                })
                .collect(),
            // Only changed content counts: neither a new mode nor a new name.
            DirstatMode::Files => damage
                .iter()
                .map(|(path, _)| (path.as_slice(), 1))
                .collect(),
        };
        let total: usize = entries.iter().map(|(_, damage)| damage).sum();
        if total == 0 {
            return Ok(());
        }
        // Directory (with trailing slash, root empty) -> own damage; children.
        let mut own = BTreeMap::<Vec<u8>, usize>::new();
        let mut children = BTreeMap::<Vec<u8>, std::collections::BTreeSet<Vec<u8>>>::new();
        for (path, damage) in entries {
            let dir = path
                .iter()
                .rposition(|&byte| byte == b'/')
                .map_or(Vec::new(), |at| path[..=at].to_vec());
            *own.entry(dir.clone()).or_default() += damage;
            let mut current = dir;
            while !current.is_empty() {
                let parent = current[..current.len() - 1]
                    .iter()
                    .rposition(|&byte| byte == b'/')
                    .map_or(Vec::new(), |at| current[..=at].to_vec());
                if !children
                    .entry(parent.clone())
                    .or_default()
                    .insert(current.clone())
                {
                    break;
                }
                current = parent;
            }
        }
        let mut lines = Vec::new();
        self.visit(b"", &own, &children, total, &mut lines);
        out.write_all(&lines)?;
        Ok(())
    }

    fn visit(
        &self,
        dir: &[u8],
        own: &std::collections::BTreeMap<Vec<u8>, usize>,
        children: &std::collections::BTreeMap<Vec<u8>, std::collections::BTreeSet<Vec<u8>>>,
        total: usize,
        out: &mut Vec<u8>,
    ) -> usize {
        let mut sum = own.get(dir).copied().unwrap_or(0);
        for child in children.get(dir).into_iter().flatten() {
            sum += self.visit(child, own, children, total, out);
        }
        // A path with only one changed subdirectory contributes to its
        // parent but has no separate line, even in cumulative mode.
        if dir.is_empty()
            || (!own.contains_key(dir) && children.get(dir).is_some_and(|dirs| dirs.len() == 1))
        {
            return sum;
        }
        let permille = sum * 1000 / total;
        let shown = permille >= self.limit && sum > 0;
        if shown {
            out.extend_from_slice(format!("{:4}.{}% ", permille / 10, permille % 10).as_bytes());
            out.extend_from_slice(dir);
            out.push(b'\n');
        }
        if shown && !self.cumulative { 0 } else { sum }
    }
}

/// Git starts the word matcher only for text. Binary patches and the
/// mandatory metadata for creations, deletions and mode changes have
/// already been printed when a bad expression is diagnosed.
fn before_word_matcher(patch: &[u8]) -> Option<usize> {
    let mut offset = 0;
    let mut start = 0;
    let mut binary = false;
    let mut metadata = false;
    for line in patch.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            if offset > 0 && !binary {
                return Some(offset);
            }
            start = offset;
            binary = false;
            metadata = false;
        } else if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            binary = true;
        } else if line.starts_with(b"--- ") {
            return Some(if metadata { offset } else { start });
        } else if !line.starts_with(b"index ") {
            metadata = true;
        }
        offset += line.len();
    }
    (!binary).then_some(offset)
}

/// Re-render a unified patch with word-level changes inside each run of
/// removed and added lines. File and hunk headers pass through unchanged.
fn render_word_diff(
    writer: &mut impl Write,
    report: &DiffReport,
    mode: WordDiff,
    algorithm: Option<DiffAlgorithm>,
    color: bool,
    pattern: Option<&std::ffi::OsStr>,
) -> Result<()> {
    let mut patch = report.diff.patch.as_slice();
    let mut invalid = None;
    let mut regex = None;
    if let Some(pattern) = pattern {
        let raw = os_bytes(pattern)?;
        let utf8 = crate::plumbing_cli::grep_cli::utf8_locale();
        match rgit_core::grep::WordRegex::compile(raw, utf8) {
            Ok(compiled) => regex = Some(compiled),
            Err(_) => {
                if let Some(end) = before_word_matcher(patch) {
                    patch = &patch[..end];
                    invalid = Some(pattern);
                }
            }
        }
    }
    let mut driver = WordDriver::Whitespace;
    let mut drivers = report.word_drivers.iter().copied().peekable();
    let mut offset = 0;
    let mut out = Vec::new();
    let (mut minus, mut plus) = (Vec::new(), Vec::new());
    let mut in_hunk = false;
    let mut binary = false;
    let mut last_plus = false;
    let mut flush =
        |out: &mut Vec<u8>, minus: &mut Vec<u8>, plus: &mut Vec<u8>, driver| -> Result<()> {
            if minus.is_empty() && plus.is_empty() {
                return Ok(());
            }
            let segments = match &mut regex {
                Some(regex) => regex.segments(minus, plus, algorithm)?,
                None => word_segments_for(minus, plus, algorithm, driver),
            };
            match mode {
                WordDiff::Plain | WordDiff::Color => {
                    for segment in &segments {
                        match segment {
                            WordSegment::Common(text) => out.extend_from_slice(text),
                            // Markers close at each line break.
                            WordSegment::Removed(text) | WordSegment::Added(text) => {
                                let removed = matches!(segment, WordSegment::Removed(_));
                                let (open, close): (&[u8], &[u8]) = match (mode, removed) {
                                    (WordDiff::Plain, true) => (b"[-", b"-]"),
                                    (WordDiff::Plain, false) => (b"{+", b"+}"),
                                    _ => (b"", b""),
                                };
                                for (index, piece) in text.split(|&byte| byte == b'\n').enumerate()
                                {
                                    if index > 0 {
                                        out.push(b'\n');
                                    }
                                    if !piece.is_empty() {
                                        if color {
                                            out.extend_from_slice(if removed {
                                                b"\x1b[31m"
                                            } else {
                                                b"\x1b[32m"
                                            });
                                        }
                                        out.extend_from_slice(open);
                                        out.extend_from_slice(piece);
                                        out.extend_from_slice(close);
                                        if color {
                                            out.extend_from_slice(b"\x1b[m");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !out.ends_with(b"\n") {
                        out.push(b'\n');
                    }
                }
                WordDiff::Porcelain => {
                    let mut open = false;
                    for segment in &segments {
                        let (prefix, text) = match segment {
                            WordSegment::Common(text) => (b' ', text),
                            WordSegment::Removed(text) => (b'-', text),
                            WordSegment::Added(text) => (b'+', text),
                        };
                        for (index, piece) in text.split(|&byte| byte == b'\n').enumerate() {
                            if index > 0 {
                                out.extend_from_slice(b"~\n");
                                open = false;
                            }
                            if !piece.is_empty() {
                                let colored = color && prefix != b' ';
                                if colored {
                                    out.extend_from_slice(if prefix == b'-' {
                                        b"\x1b[31m"
                                    } else {
                                        b"\x1b[32m"
                                    });
                                }
                                out.push(prefix);
                                out.extend_from_slice(piece);
                                out.push(b'\n');
                                if colored {
                                    out.extend_from_slice(b"\x1b[m");
                                }
                                open = true;
                            }
                        }
                    }
                    if open {
                        out.extend_from_slice(b"~\n");
                    }
                }
            }
            minus.clear();
            plus.clear();
            Ok(())
        };
    let header = |out: &mut Vec<u8>, line: &[u8]| {
        if !color || line.starts_with(b"Binary files ") {
            out.extend_from_slice(line);
            return;
        }
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        if content.starts_with(b"@@") {
            let end = content
                .windows(3)
                .position(|w| w == b" @@")
                .map_or(content.len(), |i| i + 3);
            out.extend_from_slice(b"\x1b[36m");
            out.extend_from_slice(&content[..end]);
            if let Some(title) = content[end..].strip_prefix(b" ") {
                out.extend_from_slice(b"\x1b[m \x1b[m");
                out.extend_from_slice(title);
            }
        } else {
            out.extend_from_slice(b"\x1b[1m");
            if let Some(label) = content.strip_suffix(b"\t") {
                out.extend_from_slice(label);
                out.extend_from_slice(b"\x1b[m\t\n");
                return;
            }
            out.extend_from_slice(content);
        }
        out.extend_from_slice(b"\x1b[m\n");
    };
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        let start = offset;
        offset += line.len();
        if line.starts_with(b"diff --git ") {
            flush(&mut out, &mut minus, &mut plus, driver)?;
            driver = drivers
                .next_if(|(pos, _)| *pos == start)
                .map(|(_, driver)| driver)
                .unwrap_or_default();
            in_hunk = false;
            binary = false;
            header(&mut out, line);
            continue;
        }
        if binary || line.starts_with(b"GIT binary patch") {
            binary = true;
            out.extend_from_slice(line);
            continue;
        }
        if !in_hunk {
            header(&mut out, line);
            in_hunk = line.starts_with(b"@@");
            continue;
        }
        match line.first() {
            Some(b'@') => {
                flush(&mut out, &mut minus, &mut plus, driver)?;
                header(&mut out, line);
            }
            Some(b'-') => {
                minus.extend_from_slice(&line[1..]);
                last_plus = false;
            }
            Some(b'+') => {
                plus.extend_from_slice(&line[1..]);
                last_plus = true;
            }
            Some(b'\\') => {
                let buffer = if last_plus { &mut plus } else { &mut minus };
                if buffer.ends_with(b"\n") {
                    buffer.pop();
                }
            }
            Some(b' ') => {
                flush(&mut out, &mut minus, &mut plus, driver)?;
                match mode {
                    WordDiff::Color | WordDiff::Plain if color => {
                        let value = line[1..].strip_suffix(b"\n").unwrap_or(&line[1..]);
                        let value = value.strip_suffix(b"\r").unwrap_or(value);
                        if !value.is_empty() {
                            out.extend_from_slice(value);
                            out.extend_from_slice(b"\x1b[m");
                        }
                        out.extend_from_slice(&line[value.len() + 1..]);
                    }
                    WordDiff::Color | WordDiff::Plain => out.extend_from_slice(&line[1..]),
                    WordDiff::Porcelain => {
                        let value = line.strip_suffix(b"\n").unwrap_or(line);
                        let value = value.strip_suffix(b"\r").unwrap_or(value);
                        out.extend_from_slice(value);
                        if color {
                            out.extend_from_slice(b"\x1b[m");
                        }
                        out.extend_from_slice(&line[value.len()..]);
                        if !line.ends_with(b"\n") {
                            out.push(b'\n');
                        }
                        out.extend_from_slice(b"~\n");
                    }
                }
            }
            _ => {
                flush(&mut out, &mut minus, &mut plus, driver)?;
                out.extend_from_slice(line);
            }
        }
    }
    flush(&mut out, &mut minus, &mut plus, driver)?;
    writer.write_all(&out)?;
    if let Some(pattern) = invalid {
        return Err(format!("invalid regular expression: {}", pattern.to_string_lossy()).into());
    }
    Ok(())
}
