//! Shared history options and the patch-equivalence commands.

use std::{ffi::OsString, io::Write, ops::Deref, path::Path};

use clap::{Args, Subcommand};
use rgit_core::{
    Error, Repository,
    history_filter::FilterOptions,
    patch_id::{self, Mode},
    rev_list::{PatchEquivalence, RevListOptions},
    store::{self, HashKind},
};

use crate::{Command, Result, os_bytes, query_cli};

#[derive(Subcommand)]
#[command(defer = true)]
pub enum HistoryCommand {
    /// Walk commit history.
    Log(Box<crate::daily::Log>),
    /// Compute identifiers for patches read from stdin.
    PatchId(Box<PatchIdArgs>),
    /// Identify commits with an equivalent change upstream.
    Cherry(Box<CherryArgs>),
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct FilterArgs {
    #[arg(long, value_name = "PATTERN")]
    author: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    committer: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    grep: Vec<OsString>,
    #[arg(short = 'i', long = "regexp-ignore-case")]
    ignore_case: bool,
    #[arg(short = 'F', long, overrides_with_all = ["basic_regexp", "extended_regexp", "perl_regexp", "fixed_strings"])]
    fixed_strings: bool,
    #[arg(short = 'E', long, overrides_with_all = ["basic_regexp", "perl_regexp", "extended_regexp"])]
    extended_regexp: bool,
    #[arg(short = 'P', long, overrides_with_all = ["basic_regexp", "perl_regexp"])]
    perl_regexp: bool,
    #[arg(long, overrides_with = "basic_regexp")]
    basic_regexp: bool,
    #[arg(long)]
    invert_grep: bool,
    #[arg(long)]
    all_match: bool,
    #[arg(long, visible_alias = "after", value_name = "DATE")]
    since: Option<String>,
    #[arg(long, value_name = "DATE", conflicts_with = "since")]
    since_as_filter: Option<String>,
    #[arg(long, visible_alias = "before", value_name = "DATE")]
    until: Option<String>,
}

impl FilterArgs {
    pub fn options(&self) -> Result<FilterOptions> {
        let patterns = |values: &[OsString]| -> Result<Vec<Vec<u8>>> {
            values
                .iter()
                .map(|arg| Ok(os_bytes(arg)?.to_vec()))
                .collect()
        };
        let options = FilterOptions {
            extended: self.extended_regexp,
            author: patterns(&self.author)?,
            committer: patterns(&self.committer)?,
            grep: patterns(&self.grep)?,
            fixed: self.fixed_strings,
            ignore_case: self.ignore_case,
            invert_grep: self.invert_grep,
            all_match: self.all_match,
            since: self.since.as_deref().map(history_date).transpose()?,
            since_as_filter: self
                .since_as_filter
                .as_deref()
                .map(history_date)
                .transpose()?,
            until: self.until.as_deref().map(history_date).transpose()?,
        };
        if self.perl_regexp
            && options
                .author
                .iter()
                .chain(&options.committer)
                .chain(&options.grep)
                .any(|p| p.iter().any(|b| br".^$*+?()[{|\".contains(b)))
        {
            return Err(
                "cannot use Perl-compatible regexes when not compiled with USE_LIBPCRE".into(),
            );
        }
        Ok(options)
    }

    pub(crate) fn has_identity_pattern(&self) -> bool {
        !self.author.is_empty() || !self.committer.is_empty()
    }

    pub(crate) fn active(&self) -> bool {
        !(self.author.is_empty()
            && self.committer.is_empty()
            && self.grep.is_empty()
            && self.since.is_none()
            && self.since_as_filter.is_none()
            && self.until.is_none())
    }
}

pub(crate) fn history_date(value: &str) -> Result<i64> {
    rgit_core::dates::history_date(value)
        .ok_or_else(|| format!("invalid history date '{value}'").into())
}

/// Graph selection options for `log`. Flattened beside `WalkArgs` and
/// `ParentArgs`, not inside them, so clap's builder frames stay shallow on
/// the 256 KiB parser stack.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct GraphArgs {
    /// Include merges that brought a selected change from a later parent.
    #[arg(long)]
    pub show_pulls: bool,
    #[arg(
        long,
        value_name = "COMMIT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append
    )]
    ancestry_path: Vec<OsString>,
    /// Synonym for --right-only --cherry-mark --no-merges.
    #[arg(long)]
    cherry: bool,
    #[arg(long, conflicts_with = "right_only")]
    left_only: bool,
    #[arg(long)]
    right_only: bool,
    #[arg(long)]
    boundary: bool,
    #[arg(long)]
    left_right: bool,
    #[arg(long, conflicts_with = "cherry_pick")]
    cherry_mark: bool,
    #[arg(long)]
    cherry_pick: bool,
}

/// Parent-count bounds shared by `log` and `rev-list`. The last of
/// `--merges`, `--min-parents` and `--no-min-parents` wins, and likewise
/// for the maximum.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct ParentArgs {
    #[arg(long)]
    full_history: bool,
    #[arg(long)]
    simplify_merges: bool,
    #[arg(long)]
    simplify_by_decoration: bool,
    #[arg(long, value_name = "N", overrides_with_all = ["merges", "no_min_parents"])]
    min_parents: Option<usize>,
    #[arg(long, value_name = "N", overrides_with_all = ["no_merges", "no_max_parents"])]
    max_parents: Option<usize>,
    #[arg(long, overrides_with_all = ["merges", "min_parents"])]
    no_min_parents: bool,
    #[arg(long, overrides_with_all = ["no_merges", "max_parents"])]
    no_max_parents: bool,
}

impl ParentArgs {
    /// Apply after `merges`/`no_merges` have been copied into `options`.
    pub fn apply(&self, options: &mut RevListOptions) {
        options.full_history = self.full_history;
        options.simplify_merges = self.simplify_merges;
        options.simplify_by_decoration = self.simplify_by_decoration;
        if self.no_min_parents {
            options.merges = false;
        }
        if self.no_max_parents {
            options.no_merges = false;
        }
        if self.min_parents.is_some() {
            options.merges = false;
            options.min_parents = self.min_parents;
        }
        if self.max_parents.is_some() {
            options.no_merges = false;
            options.max_parents = self.max_parents;
        }
    }
}

impl GraphArgs {
    /// Apply these options after the plain walk flags have been set.
    pub fn apply(&self, options: &mut RevListOptions) -> Result<()> {
        options.left_right = self.left_right;
        options.cherry = if self.cherry_mark {
            PatchEquivalence::Mark
        } else if self.cherry_pick {
            PatchEquivalence::Omit
        } else {
            PatchEquivalence::Ignore
        };
        if self.cherry {
            options.right_only = true;
            options.no_merges = true;
            if options.cherry == PatchEquivalence::Ignore {
                options.cherry = PatchEquivalence::Mark;
            }
        }
        options.left_only |= self.left_only;
        options.right_only |= self.right_only;
        options.boundary = self.boundary;
        if !self.ancestry_path.is_empty() {
            options.ancestry_path = true;
            for value in &self.ancestry_path {
                if !value.is_empty() {
                    options
                        .ancestry_path_commits
                        .push(os_bytes(value)?.to_vec());
                }
            }
        }
        Ok(())
    }
}

/// Revision options shared by the history commands and accepted by diff.
/// An explicit negative count still requests a walk in show.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct WalkLimits {
    #[arg(
        short = 'n',
        long,
        allow_negative_numbers = true,
        overrides_with = "max_count"
    )]
    pub(crate) max_count: Option<i32>,
    #[arg(
        long,
        default_value_t = 0,
        allow_negative_numbers = true,
        overrides_with = "skip"
    )]
    pub(crate) skip: i32,
}

impl WalkLimits {
    pub(crate) fn max_count(&self) -> Option<usize> {
        self.max_count.and_then(|n| usize::try_from(n).ok())
    }

    pub(crate) fn skip(&self) -> usize {
        usize::try_from(self.skip).unwrap_or_default()
    }
}

/// History and diff treat a negative abbreviation as full width. The
/// repository clamps the requested width to its object format.
pub(crate) fn abbreviation(value: &str) -> std::result::Result<usize, std::num::ParseIntError> {
    value
        .parse::<i64>()
        .map(|n| usize::try_from(n).unwrap_or(HashKind::Sha256.byte_len() * 2))
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct WalkArgs {
    #[arg(long)]
    pub(crate) all: bool,
    #[arg(long)]
    pub(crate) branches: bool,
    #[arg(long)]
    pub(crate) tags: bool,
    #[arg(long)]
    pub(crate) remotes: bool,
    #[arg(long)]
    pub(crate) first_parent: bool,
    #[arg(long, overrides_with_all = ["min_parents", "no_min_parents"])]
    pub(crate) merges: bool,
    #[arg(long, overrides_with_all = ["max_parents", "no_max_parents"])]
    pub(crate) no_merges: bool,
    #[command(flatten)]
    pub(crate) limits: WalkLimits,
    #[arg(long)]
    pub(crate) reverse: bool,
}

impl WalkArgs {
    /// Combine the plain walk flags with the sibling graph and parent groups.
    pub fn options(&self, graph: &GraphArgs, parents: &ParentArgs) -> Result<RevListOptions> {
        let mut options = self.plain_options();
        parents.apply(&mut options);
        graph.apply(&mut options)?;
        Ok(options)
    }

    fn plain_options(&self) -> RevListOptions {
        RevListOptions {
            all: self.all,
            branches: self.branches,
            tags: self.tags,
            remotes: self.remotes,
            first_parent: self.first_parent,
            merges: self.merges,
            no_merges: self.no_merges,
            max_count: self.limits.max_count(),
            skip: self.limits.skip(),
            reverse: self.reverse,
            ..RevListOptions::default()
        }
    }
}

// Keep these groups as siblings. Nesting selectors under the other revision
// arguments puts both generated clap builders on the 256 KiB stack at once.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct RevList {
    // Revision listing never performs rename detection.
    #[arg(long)]
    no_renames: bool,
    #[command(flatten)]
    existing: Box<query_cli::RevList>,
    #[command(flatten)]
    selectors: Box<query_cli::RefSelectors>,
    #[arg(skip)]
    pub(crate) inputs: Vec<Vec<u8>>,
    #[arg(skip)]
    pub(crate) path_separator: bool,
    #[command(flatten)]
    pub(crate) output: query_cli::ListOutput,
    #[command(flatten)]
    pub(crate) order: query_cli::RevListOrder,
    #[command(flatten)]
    pub(crate) object_walk: Box<query_cli::RevListObjects>,
    #[command(flatten)]
    pub(crate) parents: ParentArgs,
    #[command(flatten)]
    filters: Box<FilterArgs>,
}

impl RevList {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(Self, bool)> {
        let mut args = Self::default();
        let mut separator = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            if separator {
                args.existing.display.paths.push(arg.clone());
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
                let bytes = os_bytes(arg).ok()?;
                args.existing.display.revisions.push(arg.clone());
                args.inputs.push(bytes.to_vec());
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
                args.existing.traversal.limits.max_count = Some(n.parse().ok()?);
                continue;
            }
            if let Some(n) = s.strip_prefix("--skip=") {
                args.existing.traversal.limits.skip = n.parse().ok()?;
                continue;
            }
            if let Some(pat) = s.strip_prefix("--branches=") {
                args.selectors.branches.push(OsString::from(pat));
                let mut raw = b"--branches".to_vec();
                if !pat.is_empty() {
                    raw.push(b'=');
                    raw.extend_from_slice(pat.as_bytes());
                }
                args.inputs.push(raw);
                continue;
            }
            if let Some(pat) = s.strip_prefix("--tags=") {
                args.selectors.tags.push(OsString::from(pat));
                let mut raw = b"--tags".to_vec();
                if !pat.is_empty() {
                    raw.push(b'=');
                    raw.extend_from_slice(pat.as_bytes());
                }
                args.inputs.push(raw);
                continue;
            }
            if let Some(pat) = s.strip_prefix("--remotes=") {
                args.selectors.remotes.push(OsString::from(pat));
                let mut raw = b"--remotes".to_vec();
                if !pat.is_empty() {
                    raw.push(b'=');
                    raw.extend_from_slice(pat.as_bytes());
                }
                args.inputs.push(raw);
                continue;
            }
            match s {
                "--no-renames" if !args.no_renames => args.no_renames = true,
                "--no-abbrev" => {
                    use clap::FromArgMatches;
                    let matches =
                        query_cli::ListOutput::augment_args(crate::ClapCommand::new("rev-list"))
                            .try_get_matches_from(["rev-list", s])
                            .ok()?;
                    args.output = query_cli::ListOutput::from_arg_matches(&matches).ok()?;
                }
                "-n" | "--max-count" => {
                    let val = iter.next()?.to_str()?;
                    args.existing.traversal.limits.max_count = Some(val.parse().ok()?);
                }
                "--skip" => {
                    let val = iter.next()?.to_str()?;
                    args.existing.traversal.limits.skip = val.parse().ok()?;
                }
                "--count" => {
                    if args.existing.display.count {
                        return None;
                    }
                    args.existing.display.count = true;
                }
                "--first-parent" => {
                    if args.existing.traversal.first_parent {
                        return None;
                    }
                    args.existing.traversal.first_parent = true;
                }
                "--merges" => {
                    if args.existing.traversal.merges {
                        return None;
                    }
                    args.existing.traversal.merges = true;
                }
                "--no-merges" => {
                    if args.existing.traversal.no_merges {
                        return None;
                    }
                    args.existing.traversal.no_merges = true;
                }
                "--reverse" => {
                    if args.existing.traversal.reverse {
                        return None;
                    }
                    args.existing.traversal.reverse = true;
                }
                "--left-right" => {
                    if args.existing.traversal.left_right {
                        return None;
                    }
                    args.existing.traversal.left_right = true;
                }
                "--objects" => {
                    if args.existing.display.objects {
                        return None;
                    }
                    args.existing.display.objects = true;
                }
                "--no-object-names" => {
                    if args.existing.display.no_object_names {
                        return None;
                    }
                    args.existing.display.no_object_names = true;
                }
                "--use-bitmap-index" => {
                    if args.existing.display.use_bitmap_index
                        || args.existing.display.no_use_bitmap_index
                    {
                        return None;
                    }
                    args.existing.display.use_bitmap_index = true;
                }
                "--no-use-bitmap-index" => {
                    if args.existing.display.no_use_bitmap_index
                        || args.existing.display.use_bitmap_index
                    {
                        return None;
                    }
                    args.existing.display.no_use_bitmap_index = true;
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
                "--all" => {
                    args.selectors.all.push(OsString::new());
                    args.inputs.push(b"--all".to_vec());
                }
                "--branches" => {
                    args.selectors.branches.push(OsString::new());
                    args.inputs.push(b"--branches".to_vec());
                }
                "--tags" => {
                    args.selectors.tags.push(OsString::new());
                    args.inputs.push(b"--tags".to_vec());
                }
                "--remotes" => {
                    args.selectors.remotes.push(OsString::new());
                    args.inputs.push(b"--remotes".to_vec());
                }
                "--not" => {
                    args.selectors.not.push(OsString::new());
                    args.inputs.push(b"--not".to_vec());
                }
                _ => return None,
            }
        }
        Some((args, separator))
    }

    pub(crate) fn filters(&self) -> Result<Option<FilterOptions>> {
        self.filters
            .active()
            .then(|| self.filters.options())
            .transpose()
    }
}
impl Deref for RevList {
    type Target = query_cli::RevList;

    fn deref(&self) -> &Self::Target {
        &self.existing
    }
}

#[derive(Args)]
pub struct PatchIdArgs {
    #[arg(long, conflicts_with_all = ["unstable", "verbatim"])]
    stable: bool,
    #[arg(long, conflicts_with = "verbatim")]
    unstable: bool,
    #[arg(long)]
    verbatim: bool,
}

#[derive(Args)]
pub struct CherryArgs {
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
    #[command(flatten)]
    abbrev: crate::shared_args::AbbrevArgs,
    upstream: Option<OsString>,
    head: Option<OsString>,
    limit: Option<OsString>,
}

pub fn run(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    match command {
        Command::History(HistoryCommand::PatchId(args)) => {
            let (hash, configured) = match Repository::discover_history(directory) {
                Ok(repo) => {
                    let enabled = |key| {
                        repo.config_bytes(key).is_some_and(|b| {
                            [b"true".as_slice(), b"yes", b"on", b"1"]
                                .iter()
                                .any(|value| b.eq_ignore_ascii_case(value))
                        })
                    };
                    let mode = if enabled("patchid.verbatim") {
                        Mode::Verbatim
                    } else if enabled("patchid.stable") {
                        Mode::Stable
                    } else {
                        Mode::Unstable
                    };
                    (repo.object_hash(), mode)
                }
                Err(Error::Store(error)) if matches!(*error, store::Error::NotRepository(_)) => {
                    (HashKind::Sha1, Mode::Unstable)
                }
                Err(error) => return Err(error.into()),
            };
            let mode = if args.verbatim {
                Mode::Verbatim
            } else if args.stable {
                Mode::Stable
            } else if args.unstable {
                Mode::Unstable
            } else {
                configured
            };
            patch_id::read(crate::runner::stdin(), hash, mode, |entry| {
                writeln!(out, "{} {}", entry.patch, entry.commit)
            })
            .map_err(|err| match err {
                Error::Io(io) => io.into(),
                other => Box::new(other) as Box<dyn std::error::Error>,
            })?;
        }
        Command::History(HistoryCommand::Cherry(args)) => {
            let repo = Repository::discover_history(directory)?;
            let verbose = args.verbose.is_verbose();
            let rows = repo.cherry(
                args.upstream.as_deref().map(os_bytes).transpose()?,
                args.head.as_deref().map(os_bytes).transpose()?,
                args.limit.as_deref().map(os_bytes).transpose()?,
                verbose,
            )?;
            let hex_len = repo.object_hash().byte_len() * 2;
            let mut abbreviations = match args.abbrev.requested(hex_len)? {
                None | Some(None) => None,
                Some(Some(0)) => Some(repo.abbreviations(None)?),
                Some(Some(n)) => Some(repo.abbreviations(Some(n))?),
            };
            for row in rows {
                let sign = if row.equivalent { '-' } else { '+' };
                let id = match &mut abbreviations {
                    Some(view) => view.abbreviate(row.id)?,
                    None => row.id.to_string(),
                };
                if verbose {
                    write!(out, "{sign} {id} ")?;
                    out.write_all(&row.subject)?;
                    writeln!(out)?;
                } else {
                    writeln!(out, "{sign} {id}")?;
                }
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn format_message(parts: &[OsString]) -> Result<Option<Vec<u8>>> {
    if parts.is_empty() {
        return Ok(None);
    }
    let mut joined = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            joined.push(b'\n');
        }
        joined.extend_from_slice(os_bytes(part)?.as_ref());
        if !joined.ends_with(b"\n") {
            joined.push(b'\n');
        }
    }
    Ok(Some(joined))
}

fn format_single_message(part: &OsString) -> Result<Vec<u8>> {
    let mut msg = os_bytes(part)?.to_vec();
    if !msg.ends_with(b"\n") {
        msg.push(b'\n');
    }
    Ok(msg)
}

pub(crate) fn run_edit(
    out: &mut impl Write,
    err: &mut impl Write,
    repo: &Repository,
    args: &crate::HistoryEditArgs,
    directory: &Path,
    overrides: &[OsString],
) -> Result<u8> {
    use rgit_core::write::HistoryEdit;
    let Some(op) = args.operation.as_deref() else {
        writeln!(err, "error: need a subcommand")?;
        return Ok(129);
    };
    if !matches!(op, "reword" | "drop" | "split" | "fixup" | "squash") {
        writeln!(err, "error: unknown subcommand: `{op}'")?;
        return Ok(129);
    }
    let joined_msg = format_message(&args.messages)?;
    let mut split_paths = Vec::<Vec<u8>>::new();
    let mut split_first_msg = None;
    let mut split_second_msg = None;

    let edit = match op {
        "drop" => {
            if !args.paths.is_empty() || args.hunks.is_some() || !args.messages.is_empty() {
                writeln!(err, "usage: rgit history drop <commit>")?;
                return Ok(129);
            }
            HistoryEdit::Drop
        }
        "fixup" => {
            if !args.paths.is_empty() || args.hunks.is_some() || !args.messages.is_empty() {
                writeln!(err, "usage: rgit history fixup <commit>")?;
                return Ok(129);
            }
            HistoryEdit::Fixup
        }
        "reword" => {
            if !args.paths.is_empty() || args.hunks.is_some() {
                writeln!(err, "usage: rgit history reword <commit> [-m <msg>]")?;
                return Ok(129);
            }
            match joined_msg.as_deref() {
                Some(msg) => HistoryEdit::RewordWithMessage(msg),
                None => HistoryEdit::Reword,
            }
        }
        "squash" => {
            if !args.paths.is_empty() || args.hunks.is_some() {
                writeln!(
                    err,
                    "usage: rgit history squash <commit> [--ref-action=branches|head] [-m <msg>]"
                )?;
                return Ok(129);
            }
            HistoryEdit::Squash {
                message: joined_msg.as_deref(),
            }
        }
        "split" => {
            if args.paths.is_empty() && args.hunks.is_none() {
                writeln!(
                    err,
                    "usage: rgit history split <commit> [--hunks <spec>] [-m <msg>...] [-- <path>...]"
                )?;
                return Ok(129);
            }
            if args.messages.len() > 2 {
                writeln!(err, "error: history split accepts at most two -m messages")?;
                return Ok(129);
            }
            let interactive_single = args.paths.len() == 1
                && args.hunks.is_none()
                && args.messages.is_empty()
                && !args.yes;
            if interactive_single {
                let path = &args.paths[0];
                write!(
                    err,
                    "Split out {} as a separate commit [y/N]? ",
                    path.to_string_lossy()
                )?;
                err.flush()?;
                let mut answer = String::new();
                std::io::BufRead::read_line(&mut crate::runner::stdin(), &mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "a") {
                    return Ok(255);
                }
                HistoryEdit::Split(os_bytes(path)?.as_ref())
            } else {
                for path in &args.paths {
                    split_paths.push(os_bytes(path)?.to_vec());
                }
                if let Some(first) = args.messages.first() {
                    split_first_msg = Some(format_single_message(first)?);
                }
                if let Some(second) = args.messages.get(1) {
                    split_second_msg = Some(format_single_message(second)?);
                }
                HistoryEdit::SplitSpec {
                    paths: &split_paths,
                    hunks: args.hunks.as_deref(),
                    first_message: split_first_msg.as_deref(),
                    second_message: split_second_msg.as_deref(),
                }
            }
        }
        _ => unreachable!(),
    };
    let revision = args
        .revision
        .as_deref()
        .ok_or("history requires a commit")?;
    let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
    let launcher = crate::external_git::RebaseLauncher {
        repo,
        settings: &settings,
        overrides,
    };
    let request = crate::integration_request(repo, &[])?;
    let update_branches = args.ref_action.as_deref() == Some("branches");
    let updates = repo.edit_history_refs(
        os_bytes(revision)?.as_ref(),
        edit,
        update_branches,
        &request,
        &launcher,
        args.dry_run,
    )?;
    if args.dry_run {
        for (name, new, old) in updates {
            out.write_all(b"update ")?;
            out.write_all(&name)?;
            writeln!(out, " {new} {old}")?;
        }
    }
    Ok(0)
}
