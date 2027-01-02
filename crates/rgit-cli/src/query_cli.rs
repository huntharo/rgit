mod parseopt;
mod selectors;
pub(crate) use selectors::ordered_inputs;
use selectors::{Expansion, Selectors};

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use rgit_core::check_meta::decode_path_line;
use rgit_core::describe::DescribeOptions;
use rgit_core::history_filter::FilterOptions;
use rgit_core::rev_list::{
    BisectMode, MissingAction, ObjectFilter, Order, PatchEquivalence, RevListOptions, Side,
};
use rgit_core::store::attributes::Attribute;
use rgit_core::write::RefLog;
use rgit_core::{BStr, GraphLimits, Repository};

use crate::{
    Command, Result, git_path_bytes, identity, metadata_cli, os_bytes, repo_relative,
    worktree_prefix, write_entry_path, write_path,
};

// Split metadata commands across two sibling flattened families so clap's
// debug augment_subcommands frames stay small on 256 KiB parser stacks while
// keeping MetadataCommand at 16 bytes.
#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum MetadataCommand {
    /// Print version and optional build details.
    Version {
        #[arg(long)]
        build_options: bool,
    },
    /// Display help information about rgit.
    Help(Box<crate::help_cli::HelpArgs>),
    /// A tool for managing large Git repositories.
    Scalar(Box<crate::scalar_cli::ScalarArgs>),
    /// Validate and extract components from Git URLs.
    UrlParse(Box<crate::url_parse_cli::UrlParseArgs>),
    /// Run a built-in command in each configured repository.
    ForEachRepo(Box<crate::global::ForEach>),
    #[command(hide = true)]
    ListCmds(Box<ListCmds>),
    /// Arrange standard input in columns.
    Column(Box<crate::column::Column>),
    /// Write a local bug report.
    Bugreport(Box<crate::diagnostics::Bugreport>),
    /// Save repository statistics as a ZIP archive.
    Diagnose(Box<crate::diagnostics::Diagnose>),
    /// Query repository metadata.
    Repo(Box<RepoArgs>),
}

impl MetadataCommand {
    pub(crate) fn is_for_each_repo(&self) -> bool {
        matches!(self, Self::ForEachRepo(_))
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum MetadataQuery {
    /// Resolve revisions and report repository paths and formats.
    RevParse(Box<OrderedArgs>),
    /// Describe a commit using the nearest reachable tag.
    Describe(Box<Describe>),
    /// Find symbolic revision names.
    NameRev(Box<metadata_cli::NameRev>),
    /// Resolve canonical names and email addresses.
    CheckMailmap(Box<metadata_cli::CheckMailmap>),
    /// Parse or edit commit message trailers.
    InterpretTrailers(Box<OrderedArgs>),
    /// Print logical Git variables.
    Var(Box<metadata_cli::Var>),
    /// Read, set or delete a symbolic reference.
    SymbolicRef(Box<SymbolicRef>),
    /// Diagnose ignore rules for paths.
    CheckIgnore(Box<CheckIgnore>),
    /// Diagnose attributes for paths.
    CheckAttr(Box<OrderedArgs>),
    /// Inspect and manage indexed submodules.
    Submodule(Box<crate::submodule_cli::SubmoduleArgs>),
    #[command(name = "submodule--helper", hide = true)]
    SubmoduleHelper {
        #[command(subcommand)]
        action: Box<crate::submodule_cli::Helper>,
    },
}

impl MetadataQuery {
    pub(crate) fn is_check_ignore(&self) -> bool {
        matches!(self, Self::CheckIgnore(_))
    }
}

#[derive(Args)]
pub(crate) struct ListCmds {
    kinds: String,
}

fn describe_abbrev(value: &str) -> std::result::Result<usize, std::num::ParseIntError> {
    value
        .parse::<i64>()
        .map(|n| usize::try_from(n).unwrap_or(4))
}

#[derive(Args)]
pub struct Describe {
    #[arg(long)]
    contains: bool,
    #[arg(long)]
    debug: bool,
    #[arg(long)]
    tags: bool,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    first_parent: bool,
    #[arg(long)]
    always: bool,
    #[arg(long, overrides_with = "candidates")]
    exact_match: bool,
    #[arg(long, overrides_with = "exact_match")]
    candidates: Option<usize>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "-broken")]
    broken: Option<OsString>,
    #[arg(long)]
    long: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, value_parser = describe_abbrev, overrides_with = "no_abbrev")]
    abbrev: Option<usize>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "-dirty")]
    dirty: Option<OsString>,
    #[arg(long = "match")]
    patterns: Vec<OsString>,
    #[arg(long)]
    exclude: Vec<OsString>,
    revisions: Vec<OsString>,
}

// Keep the repeated ref selectors in their own clap builder frame. Their
// occurrence order is captured by selectors::ordered_inputs before decoding.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct RefSelectors {
    #[arg(long, num_args = 0, default_missing_value = "")]
    alternate_refs: Vec<OsString>,
    #[arg(long, num_args = 0, default_missing_value = "")]
    pub(crate) all: Vec<OsString>,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="")]
    pub(crate) branches: Vec<OsString>,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="")]
    pub(crate) tags: Vec<OsString>,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="")]
    pub(crate) remotes: Vec<OsString>,
    #[arg(long, require_equals = true)]
    glob: Vec<OsString>,
    #[arg(long, require_equals = true)]
    exclude: Vec<OsString>,
    #[arg(long, require_equals = true)]
    exclude_hidden: Vec<OsString>,
    #[arg(long, num_args = 0, default_missing_value = "")]
    pub(crate) not: Vec<OsString>,
    #[arg(long, num_args = 0, default_missing_value = "")]
    stdin: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct RevList {
    #[command(flatten)]
    pub(crate) traversal: RevListTraversal,
    #[command(flatten)]
    pub(crate) display: RevListDisplay,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct RevListTraversal {
    #[arg(long)]
    pub(crate) first_parent: bool,
    #[arg(long, overrides_with_all = ["min_parents", "no_min_parents"])]
    pub(crate) merges: bool,
    #[arg(long, overrides_with_all = ["max_parents", "no_max_parents"])]
    pub(crate) no_merges: bool,
    #[command(flatten)]
    pub(crate) limits: crate::history_cli::WalkLimits,
    #[arg(long)]
    pub(crate) reverse: bool,
    #[arg(long)]
    pub(crate) left_right: bool,
    #[arg(long, conflicts_with = "cherry_pick")]
    cherry_mark: bool,
    #[arg(long)]
    cherry_pick: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct RevListDisplay {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(long)]
    pub(crate) count: bool,
    #[arg(long)]
    timestamp: bool,
    #[arg(long)]
    pub(crate) no_object_names: bool,
    #[arg(long)]
    pub(crate) objects: bool,
    #[arg(long, conflicts_with = "no_use_bitmap_index")]
    pub(crate) use_bitmap_index: bool,
    #[arg(long)]
    pub(crate) no_use_bitmap_index: bool,
    pub(crate) revisions: Vec<OsString>,
    #[arg(last = true)]
    pub(crate) paths: Vec<OsString>,
}

// Separate flattened groups keep each generated clap builder frame small;
// the parser stack tests run on 256 KiB threads.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct ListOutput {
    #[arg(long, visible_alias="pretty",num_args=0..=1,require_equals=true,default_missing_value="medium",action=clap::ArgAction::Append)]
    format: Vec<String>,
    #[arg(long)]
    oneline: bool,
    #[arg(long)]
    date: Option<String>,
    #[arg(long, num_args = 0..=1, require_equals = true,
          value_parser = crate::history_cli::abbreviation, overrides_with_all = ["abbrev", "no_abbrev"])]
    abbrev: Option<usize>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long, overrides_with = "no_abbrev_commit")]
    abbrev_commit: bool,
    #[arg(long, overrides_with = "abbrev_commit")]
    no_abbrev_commit: bool,
    #[arg(long)]
    no_commit_header: bool,
    #[arg(long = "parents")]
    show_parents: bool,
}

#[derive(clap::Parser)]
struct PrettyOnly {
    #[command(flatten)]
    pretty: crate::pretty::PrettyArgs,
}

impl ListOutput {
    fn pretty(&self) -> Result<Option<crate::pretty::PrettyArgs>> {
        use clap::Parser;
        let format = crate::pretty::validated_format(&self.format)?;
        let mut argv = vec![String::from("rev-list")];
        if self.oneline {
            argv.push("--oneline".into());
        } else if let Some(format) = format {
            argv.push(format!("--format={format}"));
        } else {
            return Ok(None);
        }
        if let Some(date) = &self.date {
            argv.push(format!("--date={date}"))
        }
        if self.no_abbrev.no_abbrev {
            argv.push("--abbrev=64".into())
        } else if let Some(length) = self.abbrev {
            argv.push(format!("--abbrev={length}"))
        }
        Ok(Some(PrettyOnly::try_parse_from(argv)?.pretty))
    }
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct RevListOrder {
    #[arg(long)]
    sparse: bool,
    #[arg(long)]
    ignore_missing: bool,
    #[arg(long)]
    maximal_only: bool,
    #[arg(long)]
    graph: bool,
    #[arg(long)]
    no_walk: bool,
    #[arg(long)]
    exclude_first_parent_only: bool,
    #[arg(long, conflicts_with = "right_only")]
    left_only: bool,
    #[arg(long)]
    right_only: bool,
    /// Same as --right-only --cherry-mark --no-merges.
    #[arg(long, conflicts_with_all = ["cherry_pick", "left_only"])]
    cherry: bool,
    #[arg(long)]
    boundary: bool,
    /// Limit to commits on an ancestry path; repeatable with a commit.
    #[arg(
        long,
        value_name = "COMMIT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append
    )]
    ancestry_path: Vec<OsString>,
    #[arg(long, overrides_with_all = ["date_order", "author_date_order"])]
    pub(crate) topo_order: bool,
    #[arg(long, overrides_with_all = ["topo_order", "author_date_order"])]
    pub(crate) date_order: bool,
    #[arg(long, overrides_with_all = ["topo_order", "date_order"])]
    pub(crate) author_date_order: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub struct RevListObjects {
    #[command(flatten)]
    scope: RevListObjectScope,
    #[command(flatten)]
    filter_args: RevListObjectFilter,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct RevListObjectScope {
    #[arg(long)]
    no_kept_objects: bool,
    #[arg(long)]
    unpacked: bool,
    #[arg(long)]
    filter_provided_objects: bool,
    #[arg(long)]
    in_commit_order: bool,
    #[arg(long)]
    missing_only: bool,
    #[arg(short = 'z')]
    nul: bool,
    /// List objects and mark excluded parents of selected commits with `-`.
    #[arg(long)]
    objects_edge: bool,
    /// Like `--objects-edge`, plus include explicit excluded tips as negative edges.
    #[arg(long)]
    objects_edge_aggressive: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct RevListObjectFilter {
    /// Omit objects: blob:none, blob:limit=<n>[kmg], tree:<depth>,
    /// sparse:oid=<blob-ish> or combine:<spec>+<spec>. Repeated filters
    /// combine, as in Git.
    #[arg(long, value_name = "SPEC")]
    filter: Vec<String>,
    /// Print objects omitted by `--filter` prefixed with `~`.
    #[arg(long)]
    filter_print_omitted: bool,
    /// Print the storage size of the selected objects.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "FORMAT")]
    disk_usage: Option<String>,
    #[arg(long)]
    bisect: bool,
    #[arg(long)]
    bisect_all: bool,
    #[arg(long)]
    bisect_vars: bool,
    /// What to do with absent objects: error, allow-any, allow-promisor or print.
    #[arg(long, value_name = "ACTION")]
    missing: Option<String>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct OrderedArgs {
    #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
    args: Vec<OsString>,
}

impl OrderedArgs {
    /// Zero-Clap direct parser for `rev-parse`. Falls back to Clap whenever any
    /// argument could be intercepted as `-h`/`--help` or a global `CliOptions`
    /// flag before Clap's `trailing_var_arg` starts.
    pub(crate) fn fast_parse_rev_parse(rest: &[OsString]) -> Option<Self> {
        let mut slice = rest;
        if let Some(first) = slice.first() {
            if first == "--" {
                slice = &slice[1..];
                return Some(Self {
                    args: slice.to_vec(),
                });
            }
        } else {
            return Some(Self { args: Vec::new() });
        }
        // Only the first token before `trailing_var_arg` activates can be
        // intercepted by Clap as `-h`/`--help` or a global `CliOptions` flag.
        // Still guard against any global flag anywhere before `--` for safety.
        for arg in slice {
            let Some(s) = arg.to_str() else {
                continue;
            };
            if s == "--" {
                break;
            }
            if matches!(
                s,
                "-h" | "--help"
                    | "-C"
                    | "-c"
                    | "-p"
                    | "--paginate"
                    | "-P"
                    | "--no-pager"
                    | "--no-advice"
                    | "--no-replace-objects"
                    | "--glob-pathspecs"
                    | "--noglob-pathspecs"
                    | "--literal-pathspecs"
                    | "--icase-pathspecs"
            ) || s.starts_with("-h")
                || s.starts_with("-C")
                || s.starts_with("-c")
                || s.starts_with("-p")
                || s.starts_with("-P")
                || s.starts_with("--help=")
                || s.starts_with("--paginate=")
                || s.starts_with("--no-pager=")
            {
                return None;
            }
        }
        Some(Self {
            args: slice.to_vec(),
        })
    }
}

#[derive(Args)]
pub struct SymbolicRef {
    #[arg(long, overrides_with = "no_recurse")]
    recurse: bool,
    #[arg(long)]
    no_recurse: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long)]
    short: bool,
    #[arg(short = 'd', long)]
    delete: bool,
    #[arg(short = 'm')]
    reason: Option<OsString>,
    name: OsString,
    target: Option<OsString>,
}

#[derive(Args)]
pub struct CheckIgnore {
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(short = 'v', long)]
    verbose: bool,
    #[arg(short = 'n', long)]
    non_matching: bool,
    #[arg(long)]
    no_index: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long)]
    stdin: bool,
    paths: Vec<OsString>,
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<u8>> {
    let discover = || Repository::discover_queries(directory);
    let code = match command {
        Command::Metadata(MetadataCommand::Version { build_options }) => {
            writeln!(out, "rgit version {}", env!("CARGO_PKG_VERSION"))?;
            if *build_options {
                writeln!(out, "cpu: {}", std::env::consts::ARCH)?;
                writeln!(out, "sizeof-size_t: {}", std::mem::size_of::<usize>())?;
                writeln!(out, "default-ref-format: files\ndefault-hash: sha1")?;
            }
            0
        }
        Command::Metadata(MetadataCommand::Help(args)) => {
            crate::help_cli::run(args, directory, overrides, out)?
        }
        Command::Metadata(MetadataCommand::Scalar(args)) => {
            crate::scalar_cli::run(args, directory, overrides, out, err)?
        }
        Command::Metadata(MetadataCommand::UrlParse(args)) => crate::url_parse_cli::run(args, out)?,
        Command::Metadata(MetadataCommand::ForEachRepo(args)) => {
            crate::global::for_each(args, directory, overrides, out, err)?
        }
        Command::Metadata(MetadataCommand::ListCmds(args)) => {
            crate::global::list_commands(&args.kinds, directory, overrides, out)?
        }
        Command::Metadata(MetadataCommand::Column(args)) => {
            args.run(directory, overrides, out, err)?
        }
        Command::Metadata(MetadataCommand::Bugreport(args)) => {
            crate::diagnostics::run(directory, Some(args), None, out, err)?
        }
        Command::Metadata(MetadataCommand::Diagnose(args)) => {
            crate::diagnostics::run(directory, None, Some(args), out, err)?
        }
        Command::Metadata(MetadataCommand::Repo(args)) => {
            repo_info(&discover()?, directory, args, out, err)?
        }
        Command::MetadataQuery(MetadataQuery::NameRev(args)) => {
            metadata_cli::name_rev(args, directory, out, err)?
        }
        Command::MetadataQuery(MetadataQuery::CheckMailmap(args)) => {
            metadata_cli::check_mailmap(args, directory, overrides, out)?
        }
        Command::MetadataQuery(MetadataQuery::InterpretTrailers(args)) => {
            metadata_cli::interpret_trailers(&args.args, directory, overrides, out)?
        }
        Command::MetadataQuery(MetadataQuery::Var(args)) => {
            metadata_cli::var(args, directory, overrides, out)?
        }

        Command::MetadataQuery(MetadataQuery::Describe(args)) => {
            let repo = discover()?;
            let abbrev = if args.no_abbrev.no_abbrev {
                Some(0)
            } else {
                args.abbrev
            };
            let opts = DescribeOptions {
                tags: args.tags,
                all: args.all,
                first_parent: args.first_parent,
                exclude: &operands(&args.exclude)?,
                always: args.always,
                exact_match: args.exact_match,
                candidates: args.candidates,
                broken: args
                    .broken
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                long: args.long,
                abbrev,
                dirty: args
                    .dirty
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                patterns: &operands(&args.patterns)?,
            };
            let revisions = operands(&args.revisions)?;
            if args.contains {
                opts.validate_length()?;
                let default = [BStr::new(b"HEAD")];
                let revisions = if revisions.is_empty() {
                    &default[..]
                } else {
                    &revisions
                };
                let targets = revisions
                    .iter()
                    .map(|rev| {
                        repo.resolve(BStr::new(&[rev.as_ref(), b"^{commit}".as_slice()].concat()))
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let names = repo.revision_names_for(
                    &rgit_core::name_rev::NameRevOptions {
                        tags: !args.all,
                        name_only: true,
                        patterns: opts.patterns,
                        exclude: opts.exclude,
                    },
                    &targets,
                )?;
                let mut abbreviations = None;
                for (rev, id) in revisions.iter().zip(targets) {
                    if let Some(name) = names.name(id) {
                        out.write_all(&name)?;
                        writeln!(out)?;
                    } else if args.always {
                        let view = match &mut abbreviations {
                            Some(view) => view,
                            None => abbreviations.insert(repo.abbreviations(abbrev)?),
                        };
                        writeln!(out, "{}", view.abbreviate(id)?)?;
                    } else {
                        return Err(format!("cannot describe '{rev}'").into());
                    }
                }
            } else if revisions.is_empty() {
                if args.debug {
                    let (value, debug) = repo.describe_with_debug(None, &opts)?;
                    std::io::stderr().write_all(&debug)?;
                    out.write_all(&value)?;
                } else {
                    out.write_all(&repo.describe(None, &opts)?)?;
                }
                writeln!(out)?;
            } else {
                for revision in revisions {
                    if args.debug {
                        let (value, debug) = repo.describe_with_debug(Some(revision), &opts)?;
                        std::io::stderr().write_all(&debug)?;
                        out.write_all(&value)?;
                    } else {
                        out.write_all(&repo.describe(Some(revision), &opts)?)?;
                    }
                    writeln!(out)?;
                }
            }
            0
        }
        Command::Core(crate::CoreCommand::RevList(args)) => {
            let mut repo = discover()?;
            if args.inputs.iter().any(|arg| arg == b"--alternate-refs")
                && let Some(paths) =
                    rgit_core::environment::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            {
                repo = repo.with_read_alternates(directory, &paths)?;
            }
            rev_list(
                &repo,
                directory,
                overrides,
                out,
                args,
                args.filters()?.as_ref(),
            )?
        }
        Command::MetadataQuery(MetadataQuery::RevParse(args)) => match args.args.split_first() {
            Some((flag, operands)) if flag == "--parseopt" => parseopt::run(out, operands)?,
            Some((flag, [path])) if flag == "--resolve-git-dir" => {
                let resolved =
                    rgit_core::store::discover::resolve_git_dir(directory, Path::new(path))?;
                if resolved.is_absolute() {
                    write_path(out, &resolved)?;
                } else {
                    out.write_all(&git_path_bytes(&resolved)?)?;
                    writeln!(out)?;
                }
                0
            }
            Some((flag, operands)) if flag == "--sq-quote" => {
                quote_revision_args(out, operands)?;
                0
            }
            Some((flag, [])) if flag == "--local-env-vars" => {
                write_local_env_vars(out)?;
                0
            }
            _ => rev_parse(&discover()?, directory, overrides, out, &args.args)?,
        },
        Command::MetadataQuery(MetadataQuery::SymbolicRef(args)) => {
            symbolic_ref(&discover()?, out, args)?
        }
        Command::MetadataQuery(MetadataQuery::CheckIgnore(args)) => {
            check_ignore(&discover()?, directory, out, args)?
        }
        Command::MetadataQuery(MetadataQuery::CheckAttr(args)) => {
            check_attr(&discover()?, directory, overrides, out, &args.args)?
        }
        Command::MetadataQuery(MetadataQuery::SubmoduleHelper { action }) => {
            crate::submodule_cli::helper(action, directory, out)?
        }
        Command::MetadataQuery(MetadataQuery::Submodule(args)) => {
            crate::submodule_cli::run(args, directory, overrides, out, err)?
        }
        Command::Core(crate::CoreCommand::SparseCheckout { action }) => {
            crate::sparse_cli::run(action, &discover()?, directory, out)?
        }
        _ => return Ok(None),
    };
    Ok(Some(code))
}

fn operands(values: &[OsString]) -> Result<Vec<&BStr>> {
    values.iter().map(|arg| os_bytes(arg)).collect()
}

pub(crate) fn object_filter(specs: &[String]) -> Result<Option<ObjectFilter>> {
    Ok(match specs {
        [] => None,
        [one] => Some(ObjectFilter::parse_spec(one)?),
        many => Some(ObjectFilter::Combine(
            many.iter()
                .map(|spec| ObjectFilter::parse_spec(spec))
                .collect::<std::result::Result<_, _>>()?,
        )),
    })
}

/// Only inspect revision slots. A literal dash after -- (or an input to
/// diff --no-index) is not the previous-checkout shorthand used by switch.
pub(crate) fn check_revision_operands(
    command: &str,
    args: &clap::ArgMatches,
    separated: bool,
) -> Result<Option<u8>> {
    let key = match command {
        "ls-tree" => "revision",
        "diff" if args.get_flag("no_index") => return Ok(None),
        "log" | "rev-list" | "show" | "diff" | "describe" => "revisions",
        _ => return Ok(None),
    };
    for arg in args.get_raw(key).into_iter().flatten() {
        if arg == "-" {
            match command {
                "rev-list" | "diff" => {
                    diagnostic!("error: invalid option: -");
                    return Ok(Some(129));
                }
                "ls-tree" | "describe" => return Err("Not a valid object name -".into()),
                _ => return Err("unrecognized argument: -".into()),
            }
        }
        if arg.is_empty() && !matches!(command, "ls-tree" | "describe") {
            return Err(if separated {
                "bad revision ''"
            } else {
                "ambiguous argument '': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
            }.into());
        }
    }
    Ok(None)
}

/// Whether a `rev-parse` argument that names no revision is an existing
/// path. Git looks from the directory the command runs in, so `.` and `..`
/// exist with or without a worktree, and a bare repository or a Git
/// directory offers the files it holds.
fn operand_path_exists(
    repo: &Repository,
    directory: &Path,
    inside_worktree: bool,
    path: &[u8],
) -> Result<bool> {
    if repo.revision_path_exists(directory, path)? {
        return Ok(true);
    }
    // An empty name is no path. Joined to the directory it would name the
    // directory itself.
    if path.is_empty() {
        return Ok(false);
    }
    let separator = |byte: &u8| *byte == b'/' || cfg!(windows) && *byte == b'\\';
    if path.first().is_some_and(|byte| !separator(byte))
        && path
            .split(separator)
            .all(|part| matches!(part, b"" | b"." | b".."))
    {
        return Ok(true);
    }
    if inside_worktree {
        return Ok(false);
    }
    // No worktree confines this lookup, and it reads nothing but whether the
    // name exists. Git for Windows looks a name up without the separators
    // that end it, so there `HEAD/` names the file.
    let path = match path.iter().rposition(|byte| !separator(byte)) {
        Some(last) if cfg!(windows) => &path[..=last],
        _ => path,
    };
    let Ok(name) = crate::native_path(path) else {
        return Ok(false);
    };
    Ok(std::fs::symlink_metadata(directory.join(name)).is_ok())
}

/// The name to look a `rev-parse` path up by from `directory`. `--prefix`
/// puts a path below the top of the worktree, wherever the command runs, so
/// the name first steps up to the top.
fn below_prefix<'a>(
    path: &'a [u8],
    prefixed: bool,
    directory: &Path,
    worktree: Option<&Path>,
) -> Cow<'a, [u8]> {
    if prefixed
        && let Some(root) = worktree
        && let Ok(below) = directory.strip_prefix(root)
    {
        let depth = below.components().count();
        if depth > 0 {
            return Cow::Owned([b"../".repeat(depth).as_slice(), path].concat());
        }
    }
    Cow::Borrowed(path)
}

// After the first implicit path, later arguments are paths as well.
// Unlike explicit pathspecs after --, literal paths must already exist.
fn check_implicit_path(repo: &Repository, directory: &Path, path: &[u8]) -> Result<()> {
    if path.starts_with(b"-") {
        return Err(format!(
            "option '{}' must come before non-option arguments",
            BStr::new(path)
        )
        .into());
    }
    if !path.iter().any(|b| b"*?[".contains(b)) && !repo.revision_path_exists(directory, path)? {
        return Err(format!("{}: no such path in the working tree.", BStr::new(path)).into());
    }
    Ok(())
}

fn implicit_paths(
    repo: &Repository,
    directory: &Path,
    args: &[OsString],
    start: usize,
) -> Result<usize> {
    for path in &args[start + 1..] {
        check_implicit_path(repo, directory, os_bytes(path)?)?;
    }
    Ok(start)
}

/// Git log accepts a bare symmetric range even when a path shares its
/// spelling. Show, diff and rev-list require an explicit separator then.
pub(crate) enum BareRange {
    PreferRevision,
    CheckAmbiguity,
}

/// Without a separator the first existing non-revision starts the path list.
/// Do not apply this to revisions read from stdin or expanded ref selectors.
pub(crate) fn revision_count(
    repo: &Repository,
    directory: &Path,
    args: &[OsString],
    bare_range: BareRange,
) -> Result<usize> {
    for (i, arg) in args.iter().enumerate() {
        let name = os_bytes(arg)?;
        if name == ".." {
            // The pathspec parser checks worktree containment below.
            return implicit_paths(repo, directory, args, i);
        }
        if !repo.revision_path_exists(directory, name)? {
            continue;
        }
        if name == "..." {
            if matches!(bare_range, BareRange::PreferRevision) {
                continue;
            }
        } else {
            match repo.resolve(name) {
                Ok(_) => {}
                Err(rgit_core::Error::Store(cause))
                    if matches!(
                        cause.as_ref(),
                        rgit_core::store::Error::MissingRef(_)
                            | rgit_core::store::Error::InvalidRef(_)
                    ) =>
                {
                    return implicit_paths(repo, directory, args, i);
                }
                Err(error) => return Err(error.into()),
            }
        }
        return Err(format!("ambiguous argument '{name}': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'").into());
    }
    Ok(args.len())
}

pub(crate) fn run_rev_list_with_repo(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &crate::history_cli::RevList,
) -> Result<u8> {
    if args.inputs.iter().any(|arg| arg == b"--alternate-refs")
        && let Some(paths) = rgit_core::environment::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES")
    {
        let repo =
            Repository::discover_history(directory)?.with_read_alternates(directory, &paths)?;
        return rev_list(
            &repo,
            directory,
            overrides,
            out,
            args,
            args.filters()?.as_ref(),
        );
    }
    rev_list(
        repo,
        directory,
        overrides,
        out,
        args,
        args.filters()?.as_ref(),
    )
}

fn rev_list(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &crate::history_cli::RevList,
    filters: Option<&FilterOptions>,
) -> Result<u8> {
    let mut out = std::io::BufWriter::new(out);
    let out = &mut out;
    let (order, walk) = (&args.order, &args.object_walk);
    let (traversal, display) = (&args.traversal, &args.display);
    let (scope, filter_args) = (&walk.scope, &walk.filter_args);
    if order.graph {
        if order.no_walk {
            return Err("options '--no-walk' and '--graph' cannot be used together".into());
        }
        return Err("rev-list --graph is unsupported".into());
    }
    if args.inputs.is_empty() && !filter_args.bisect {
        return Err("rev-list needs at least one revision or ref selector".into());
    }
    let count = if args.path_separator {
        display.revisions.len()
    } else {
        revision_count(
            repo,
            directory,
            &display.revisions,
            BareRange::CheckAmbiguity,
        )?
    };
    let paths = if args.path_separator {
        display.paths.as_slice()
    } else {
        &display.revisions[count..]
    };
    let Some(roots) = selectors::roots(repo, directory, overrides, args, count)? else {
        return Ok(129);
    };
    let objects = display.objects || scope.objects_edge || scope.objects_edge_aggressive;
    let cherry_mark = traversal.cherry_mark || order.cherry;
    if display.count && (traversal.left_right || cherry_mark) && objects {
        return Err("marked counting and --objects cannot be used together".into());
    }
    if !objects && !filter_args.filter.is_empty() {
        return Err("object filtering requires --objects".into());
    }
    let mut object_type = None;
    let mut filters_by_size = Vec::new();
    for spec in &filter_args.filter {
        if let Some(kind) = spec.strip_prefix("object:type=") {
            use rgit_core::ObjectKind;
            object_type = Some(match kind {
                "tree" => ObjectKind::Tree,
                "blob" => ObjectKind::Blob,
                "commit" => ObjectKind::Commit,
                "tag" => ObjectKind::Tag,
                _ => return Err(format!("invalid filter-spec '{spec}'").into()),
            });
        } else {
            filters_by_size.push(spec.clone());
        }
    }
    let filter = object_filter(&filters_by_size)?;
    let missing = match filter_args.missing.as_deref() {
        None | Some("error") => MissingAction::Error,
        Some("allow-any") => MissingAction::AllowAny,
        Some("allow-promisor") => MissingAction::AllowPromisor,
        Some("print" | "print-info") => MissingAction::Print,
        Some(other) => return Err(format!("invalid argument to --missing: '{other}'").into()),
    };
    if scope.missing_only {
        if missing != MissingAction::Print {
            return Err("--missing-only requires --missing=print or --missing=print-info".into());
        }
        if display.count || filter_args.disk_usage.is_some() {
            let other = if display.count {
                "--count"
            } else {
                "--disk-usage"
            };
            return Err(
                format!("options '--missing-only' and '{other}' cannot be used together").into(),
            );
        }
    }
    let human = match filter_args.disk_usage.as_deref() {
        None | Some("") => false,
        Some("human") => true,
        Some(other) => {
            return Err(format!(
                "invalid value for '--disk-usage=<format>': '{other}', the only allowed format is 'human'"
            )
            .into());
        }
    };
    let presentation = &args.output;
    let pretty = presentation.pretty()?;
    let mut options = RevListOptions {
        include_parents: presentation.show_parents || pretty.is_some(),
        read_grafts: true,
        maximal_only: order.maximal_only,
        no_walk: order.no_walk,
        sparse_history: order.sparse,
        ignore_missing: order.ignore_missing,
        object_type,
        filter_provided_objects: scope.filter_provided_objects,
        no_kept_objects: scope.no_kept_objects,
        unpacked: scope.unpacked,
        in_commit_order: scope.in_commit_order,
        exclude_first_parent_only: order.exclude_first_parent_only,
        first_parent: traversal.first_parent,
        merges: traversal.merges,
        no_merges: traversal.no_merges || order.cherry,
        max_count: traversal.limits.max_count(),
        skip: traversal.limits.skip(),
        reverse: traversal.reverse,
        objects,
        disk_usage: filter_args.disk_usage.is_some(),
        cherry: if cherry_mark {
            PatchEquivalence::Mark
        } else if traversal.cherry_pick {
            PatchEquivalence::Omit
        } else {
            PatchEquivalence::Ignore
        },
        order: if order.topo_order {
            Order::Topo
        } else if order.date_order {
            Order::Date
        } else if order.author_date_order {
            Order::AuthorDate
        } else {
            Order::Default
        },
        left_only: order.left_only,
        right_only: order.right_only || order.cherry,
        ancestry_path: !order.ancestry_path.is_empty(),
        ancestry_path_commits: order
            .ancestry_path
            .iter()
            .filter(|value| !value.is_empty())
            .map(|value| os_bytes(value).map(|bytes| bytes.to_vec()))
            .collect::<Result<_>>()?,
        boundary: order.boundary,
        object_ids_only: display.no_object_names,
        objects_edge: scope.objects_edge || scope.objects_edge_aggressive,
        objects_edge_aggressive: scope.objects_edge_aggressive,
        filter,
        filter_print_omitted: filter_args.filter_print_omitted,
        missing,
        count_only: display.count && filter_args.disk_usage.is_none() && !filter_args.bisect_vars,
        bisect_refs: filter_args.bisect,
        bisect: if filter_args.bisect_all {
            Some(BisectMode::All)
        } else if filter_args.bisect || filter_args.bisect_vars {
            Some(BisectMode::Midpoint)
        } else {
            None
        },
        ..RevListOptions::default()
    };
    args.parents.apply(&mut options);
    if !paths.is_empty() {
        let prefix = if repo.is_bare() {
            Vec::new()
        } else {
            crate::worktree_prefix(repo, directory)?
        };
        options.paths = crate::pathspec_arguments(repo, &prefix, paths)?;
    }
    // Disambiguation may have consumed every positional as a path.
    // Selectors and stdin are valid even when they expand to no tips.
    if count == 0
        && !filter_args.bisect
        && !args
            .inputs
            .iter()
            .any(|arg| arg.starts_with(b"--") && arg != b"--not" && !arg.starts_with(b"--exclude"))
    {
        return Ok(129);
    }
    let revisions: Vec<_> = roots.iter().map(BStr::new).collect();
    let limits = GraphLimits::default();
    if display.quiet.is_quiet() {
        if let Some(filters) = filters {
            repo.rev_list_filtered(&revisions, &options, limits, filters)?;
        } else {
            repo.rev_list(&revisions, &options, limits)?;
        }
        return Ok(0);
    }
    if display.count
        && filter_args.disk_usage.is_none()
        && (objects || display.use_bitmap_index)
        && !display.no_use_bitmap_index
        && !traversal.left_right
        && filters.is_none()
        && let Some(count) = repo.bitmap_object_count(&revisions, &options)?
    {
        writeln!(out, "{count}")?;
        return Ok(0);
    }
    if display.count
        && !objects
        && filter_args.disk_usage.is_none()
        && !filter_args.bisect_vars
        && !traversal.left_right
        && !cherry_mark
        && filters.is_none()
        && let Some(count) = repo.rev_list_count(&revisions, &options, limits)?
    {
        writeln!(out, "{count}")?;
        return Ok(0);
    }

    let end = if scope.nul { b"\0" } else { b"\n" };
    if !display.count
        && !display.timestamp
        && display.objects
        && !options.include_parents
        && display.use_bitmap_index
        && filter_args.disk_usage.is_none()
        && !traversal.left_right
        && !traversal.cherry_mark
        && filters.is_none()
        && let Some(objects) = repo.bitmap_objects(&revisions, &options)?
    {
        // A bitmap traversal prints object names without paths.
        for (_, id) in objects {
            write!(out, "{id}")?;
            out.write_all(end)?;
        }
        return Ok(0);
    }
    let result = if let Some(filters) = filters {
        repo.rev_list_filtered(&revisions, &options, limits, filters)?
    } else {
        repo.rev_list(&revisions, &options, limits)?
    };
    if let Some(error) = &result.graph_warning {
        diagnostic!("warning: {error}; using object history");
    }
    if filter_args.bisect_vars && result.bisect.is_none() {
        return Ok(1);
    }
    if filter_args.bisect_vars && (!filter_args.bisect_all || display.count) {
        if filter_args.bisect_all {
            writeln!(out, "------")?;
        }
        return bisect_vars(out, result.bisect.as_ref());
    }
    if let Some(total) = result.disk_usage {
        if human {
            writeln!(out, "{}", humanize_bytes(total))?;
        } else {
            writeln!(out, "{total}")?;
        }
        return Ok(0);
    }
    if display.count
        && !filter_args.bisect_vars
        && let Some([left, right]) = result.side_counts
    {
        if traversal.left_right {
            write!(out, "{left}\t{right}")?;
        } else {
            write!(out, "{}", left + right)?;
        }
        // Sides are counted alone only when no commit has an equivalent.
        if cherry_mark {
            write!(out, "\t0")?;
        }
        writeln!(out)?;
        return Ok(0);
    }
    if display.count && !filter_args.bisect_vars {
        let equivalent = result
            .commits
            .iter()
            .filter(|entry| entry.equivalent)
            .count();
        let total =
            result.commits.len() + result.objects.len() + result.boundary.len() - equivalent;
        if traversal.left_right {
            let left = result
                .commits
                .iter()
                .filter(|entry| entry.side == Side::Left && !entry.equivalent)
                .count();
            write!(out, "{left}\t{}", total - left)?;
        } else {
            write!(out, "{total}")?;
        }
        if cherry_mark {
            write!(out, "\t{equivalent}")?;
        }
        writeln!(out)?;
        return Ok(0);
    }
    if scope.missing_only {
        return write_missing(out, &result, walk);
    }
    if !display.timestamp
        && !traversal.left_right
        && !cherry_mark
        && pretty.is_none()
        && !presentation.show_parents
        && !presentation.oneline
        && !presentation.abbrev_commit
        && !filter_args.bisect_all
        && !filter_args.bisect_vars
        && !filter_args.filter_print_omitted
        && result.objects.is_empty()
        && result.edges.is_empty()
        && result.boundary.is_empty()
        && result.missing.is_empty()
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        const CHUNK_BYTES: usize = 64 * 1024;
        let hex_len = repo.object_hash().byte_len() * 2;
        let row_len = hex_len + end.len();
        let mut buf = Vec::with_capacity(
            result
                .commits
                .len()
                .saturating_mul(row_len)
                .min(CHUNK_BYTES),
        );
        let mut hex = [0u8; 64];
        for entry in &result.commits {
            if buf.len() + row_len > CHUNK_BYTES && !buf.is_empty() {
                out.write_all(&buf)?;
                buf.clear();
            }
            for (pair, &byte) in hex
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(entry.id.as_bytes())
            {
                pair[0] = HEX[usize::from(byte >> 4)];
                pair[1] = HEX[usize::from(byte & 0x0f)];
            }
            buf.extend_from_slice(&hex[..hex_len]);
            buf.extend_from_slice(end);
        }
        if !buf.is_empty() {
            out.write_all(&buf)?;
        }
        return Ok(0);
    }
    for edge in &result.edges {
        writeln!(out, "-{edge}")?;
    }
    let boundary = |out: &mut dyn Write, id: &rgit_core::ObjectId| -> Result<()> {
        write!(out, "-{id}")?;
        if presentation.show_parents
            && let Some(parents) = result.parents.get(id)
        {
            for parent in parents {
                write!(out, " {parent}")?;
            }
        }
        out.write_all(end)?;
        Ok(())
    };
    if traversal.reverse {
        for id in result.boundary.iter().rev() {
            boundary(out, id)?;
        }
    }
    let format = pretty
        .as_ref()
        .map(|args| args.format(repo, directory, &[], false))
        .transpose()?;
    let mut reader = format
        .as_ref()
        .map(|_| rgit_core::plumbing::ObjectReader::new(repo))
        .transpose()?;
    let effective_abbrev = if presentation.no_abbrev.no_abbrev {
        Some(repo.object_hash().byte_len() * 2)
    } else {
        presentation.abbrev
    };
    let mut abbreviations = (format.is_some()
        || (presentation.abbrev_commit && !presentation.no_abbrev_commit))
        .then(|| repo.abbreviations(effective_abbrev))
        .transpose()?;
    let mut header = Vec::new();
    let mut written = 0;
    let mut write_objects = |out: &mut dyn Write, until: usize| -> Result<()> {
        for entry in &result.objects[written..until] {
            write!(out, "{}", entry.id)?;
            if !display.no_object_names {
                if scope.nul {
                    if !entry.name.is_empty() {
                        out.write_all(b"\0path=")?;
                        out.write_all(&entry.name)?;
                    }
                } else {
                    out.write_all(b" ")?;
                    out.write_all(
                        entry
                            .name
                            .split(|&byte| byte == b'\n')
                            .next()
                            .unwrap_or_default(),
                    )?;
                }
            }
            out.write_all(end)?;
        }
        written = until;
        Ok(())
    };
    for (index, entry) in result.commits.iter().enumerate() {
        if index > 0
            && let Some(&until) = result.object_ends.get(index - 1)
        {
            write_objects(out, until)?;
        }
        if display.timestamp {
            write!(out, "{} ", entry.time)?;
        }
        let mark = if entry.equivalent {
            Some(b'=')
        } else if traversal.left_right {
            Some(if entry.side == Side::Left { b'<' } else { b'>' })
        } else if cherry_mark {
            Some(b'+')
        } else {
            None
        };
        header.clear();
        if let Some(mark) = mark {
            header.push(mark)
        }
        let short = abbreviations
            .as_mut()
            .map(|view| view.abbreviate(entry.id))
            .transpose()?
            .unwrap_or_default();
        if (presentation.oneline || presentation.abbrev_commit)
            && !presentation.no_abbrev_commit
            && !presentation.no_abbrev.no_abbrev
        {
            header.extend_from_slice(short.as_bytes());
        } else {
            write!(header, "{}", entry.id)?;
        }
        let parents = result
            .parents
            .get(&entry.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if presentation.show_parents {
            for parent in parents {
                write!(header, " {parent}")?
            }
        }
        if let (Some(format), Some(reader)) = (&format, &mut reader) {
            let object = reader.by_id(entry.id)?;
            let history = rgit_core::log_show::HistoryEntry {
                id: entry.id,
                abbreviation: short,
                source: Vec::new(),
                data: object.data,
                shallow: parents.is_empty(),
                graph_parents: None,
                skipped_graph_rows: Vec::new(),
                display_parents: parents.to_vec(),
                decorations: Vec::new(),
                files: Vec::new(),
                name_status: false,
                diff: Default::default(),
                mark: None,
            };
            let mut body = Vec::new();
            crate::pretty::history(
                &mut body,
                &[history],
                format,
                false,
                Default::default(),
                &mut None,
            )?;
            if format.is_oneline() {
                out.write_all(&header)?;
                if let Some(space) = body.iter().position(|&c| c == b' ') {
                    out.write_all(&body[space..])?
                } else {
                    writeln!(out)?
                }
            } else {
                if format.separates() || !presentation.no_commit_header {
                    out.write_all(b"commit ")?;
                    out.write_all(&header)?;
                    writeln!(out)?;
                }
                let content = if format.separates() {
                    body.splitn(2, |&c| c == b'\n').nth(1).unwrap_or_default()
                } else {
                    &body
                };
                out.write_all(content)?;
                if format.separates()
                    || presentation
                        .format
                        .last()
                        .is_some_and(|f| f.starts_with("format:"))
                    || !content.ends_with(b"\n")
                {
                    writeln!(out)?
                }
            }
            continue;
        }
        if filter_args.bisect_all
            && let Some(bisect) = &result.bisect
        {
            write!(out, "{} (", entry.id)?;
            if let Some(labels) = bisect.decorations.get(&entry.id) {
                for label in labels {
                    out.write_all(label)?;
                    out.write_all(b", ")?;
                }
            }
            writeln!(out, "dist={})", bisect.distances[&entry.id])?;
        } else {
            out.write_all(&header)?;
            out.write_all(end)?;
        }
    }
    if !traversal.reverse {
        for id in &result.boundary {
            boundary(out, id)?;
        }
    }
    write_objects(out, result.objects.len())?;
    if filter_args.filter_print_omitted {
        for id in &result.omitted {
            writeln!(out, "~{id}")?;
        }
    }
    if filter_args.bisect_vars {
        writeln!(out, "------")?;
        return bisect_vars(out, result.bisect.as_ref());
    }
    write_missing(out, &result, walk)
}

fn write_missing(
    out: &mut impl Write,
    result: &rgit_core::rev_list::RevList,
    walk: &RevListObjects,
) -> Result<u8> {
    let (scope, filter_args) = (&walk.scope, &walk.filter_args);
    for id in &result.missing {
        if !scope.nul && !scope.missing_only {
            out.write_all(b"?")?;
        }
        write!(out, "{id}")?;
        let sep = if scope.nul { b"\0" } else { b" " };
        if scope.nul {
            out.write_all(b"\0missing=yes")?;
        }
        if filter_args.missing.as_deref() == Some("print-info")
            && let Some((kind, path)) = result.missing_info.get(id)
        {
            if !path.is_empty() {
                out.write_all(sep)?;
                out.write_all(b"path=")?;
                crate::write_quoted_path(out, path, scope.nul, true)?;
            }
            out.write_all(sep)?;
            write!(out, "type={}", kind.as_str())?;
        }
        out.write_all(if scope.nul { b"\0" } else { b"\n" })?;
    }
    Ok(0)
}

fn bisect_vars(
    out: &mut impl Write,
    result: Option<&rgit_core::rev_list::BisectResult>,
) -> Result<u8> {
    let Some(result) = result else { return Ok(1) };
    let good = (result.total - result.reachable) as i64 - 1;
    let bad = result.reachable as i64 - 1;
    writeln!(out, "bisect_rev='{}'", result.revision)?;
    writeln!(out, "bisect_nr={}", good.max(bad))?;
    writeln!(out, "bisect_good={good}")?;
    writeln!(out, "bisect_bad={bad}")?;
    writeln!(out, "bisect_all={}", result.total)?;
    writeln!(out, "bisect_steps={}", result.steps)?;
    Ok(0)
}

/// Present a byte count with binary units, as `--disk-usage=human` does.
fn humanize_bytes(bytes: u64) -> String {
    // Each unit rounds half of its last displayed hundredth up.
    const UNITS: [(u32, u64, &str); 3] =
        [(30, 5_368_709, "GiB"), (20, 5_243, "MiB"), (10, 5, "KiB")];
    for (shift, rounding, unit) in UNITS {
        if bytes > 1 << shift {
            let rounded = bytes + rounding;
            let whole = rounded >> shift;
            let fraction = ((rounded & ((1 << shift) - 1)) * 100) >> shift;
            return format!("{whole}.{fraction:02} {unit}");
        }
    }
    if bytes == 1 {
        "1 byte".to_owned()
    } else {
        format!("{bytes} bytes")
    }
}

#[derive(Clone, Copy)]
enum PathFormat {
    Relative,
    Absolute,
}

#[derive(Clone, Copy)]
enum SymbolicName {
    AsGiven,
    Full,
    Abbreviated { strict: bool },
}

fn quote_arg(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'\'');
    for &byte in bytes {
        if matches!(byte, b'\'' | b'!') {
            out.extend_from_slice(&[b'\'', b'\\', byte, b'\'']);
        } else {
            out.push(byte)
        }
    }
    out.push(b'\'');
}

fn quote_revision_args(out: &mut impl Write, args: &[OsString]) -> Result<()> {
    let mut quoted = Vec::new();
    for arg in args {
        quoted.clear();
        quoted.push(b' ');
        quote_arg(&mut quoted, os_bytes(arg)?.as_ref());
        out.write_all(&quoted)?;
    }
    writeln!(out)?;
    Ok(())
}

fn write_local_env_vars(out: &mut impl Write) -> Result<()> {
    out.write_all(b"GIT_ALTERNATE_OBJECT_DIRECTORIES\nGIT_CONFIG\nGIT_CONFIG_PARAMETERS\nGIT_CONFIG_COUNT\nGIT_OBJECT_DIRECTORY\nGIT_DIR\nGIT_WORK_TREE\nGIT_IMPLICIT_WORK_TREE\nGIT_GRAFT_FILE\nGIT_INDEX_FILE\nGIT_NO_REPLACE_OBJECTS\nGIT_REPLACE_REF_BASE\nGIT_PREFIX\nGIT_SHALLOW_FILE\nGIT_COMMON_DIR\n")?;
    Ok(())
}

/// Revision flags belong to both categories. Resolved IDs and paths
/// (including the separator) are operands, even with a leading dash.
#[derive(Default)]
struct RevOutput {
    no_revs: bool,
    revs_only: bool,
    no_flags: bool,
    flags_only: bool,
    sq: bool,
    abbreviations: Option<rgit_core::log_show::Abbreviations>,
}

impl RevOutput {
    fn paths(&self) -> bool {
        !self.revs_only && !self.flags_only
    }

    fn prefixed<'a>(raw: &'a [u8], prefix: Option<&[u8]>) -> Result<Cow<'a, [u8]>> {
        if let Some(prefix) = prefix
            && !crate::native_path(raw)?.is_absolute()
        {
            return Ok(Cow::Owned([prefix, raw].concat()));
        }
        Ok(Cow::Borrowed(raw))
    }

    fn path(&self, out: &mut impl Write, raw: &[u8], prefix: Option<&[u8]>) -> Result<()> {
        self.argument(out, &Self::prefixed(raw, prefix)?)
    }

    fn argument(&self, out: &mut impl Write, raw: &[u8]) -> Result<()> {
        if self.sq {
            out.write_all(b"'")?;
            for (i, chunk) in raw.split(|&b| b == b'\'').enumerate() {
                if i != 0 {
                    out.write_all(b"'\\''")?;
                }
                out.write_all(chunk)?;
            }
            out.write_all(b"' ")?;
        } else {
            out.write_all(raw)?;
            writeln!(out)?;
        }
        Ok(())
    }

    fn revision(&self, out: &mut impl Write, negative: bool, raw: &[u8]) -> Result<()> {
        if !self.no_revs {
            if negative {
                out.write_all(b"^")?;
            }
            self.argument(out, raw)?;
        }
        Ok(())
    }

    fn flag(&self, out: &mut impl Write, raw: &[u8]) -> Result<()> {
        let rev = matches!(
            raw,
            b"--date-order"
                | b"--dense"
                | b"--header"
                | b"--ignore-missing"
                | b"--no-max-parents"
                | b"--no-min-parents"
                | b"--no-merges"
                | b"--objects"
                | b"--objects-edge"
                | b"--parents"
                | b"--pretty"
                | b"--sparse"
                | b"--topo-order"
                | b"--unpacked"
        ) || [
            b"--max-count=".as_slice(),
            b"--max-age=",
            b"--min-age=",
            b"--max-parents=",
            b"--min-parents=",
            b"-n",
        ]
        .iter()
        .any(|p| raw.starts_with(p))
            || raw.get(1).is_some_and(u8::is_ascii_digit);
        if !self.no_flags && !(if rev { self.no_revs } else { self.revs_only }) {
            self.argument(out, raw)?;
        }
        Ok(())
    }
}

fn rev_parse(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &[OsString],
) -> Result<u8> {
    let git = dunce::canonicalize(repo.git_dir())?;
    let common = dunce::canonicalize(repo.common_dir())?;
    let checkout = repo.work_dir().map(dunce::canonicalize).transpose()?;
    let worktree = checkout
        .as_deref()
        .filter(|root| directory.starts_with(root) && !directory.starts_with(&git));
    let git_spelling = if let Some(explicit) =
        rgit_core::store::discover::Selection::explicit_git_dir()
        && worktree.is_none_or(|root| root == directory)
    {
        Some(rgit_core::store::discover::resolve_git_dir(
            directory, &explicit,
        )?)
    } else if git == directory.join(".git") {
        Some(PathBuf::from(".git"))
    } else {
        None
    };
    let mut verify = false;
    let mut output = RevOutput::default();
    let mut quiet = false;
    let mut short = None;
    let mut symbolic = None;
    let mut path_format = None;
    let mut candidates = Vec::new();
    let mut prefix: Option<&[u8]> = None;
    let mut fallback: Option<&[u8]> = None;
    let has_separator = args.iter().any(|arg| arg == "--");
    let mut saw_revision = false;
    let mut flags = true;
    let mut selectors = Selectors::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let raw: &[u8] = os_bytes(arg)?.as_ref();
        if flags {
            match selectors.expand(repo, directory, overrides, raw, false)? {
                Expansion::Incompatible => return Ok(255),
                Expansion::Refs(refs) => {
                    for reference in refs {
                        saw_revision = true;
                        if output.no_revs {
                            continue;
                        }
                        match symbolic {
                            Some(SymbolicName::AsGiven) => {
                                let name = if raw.starts_with(b"--branches") {
                                    reference.name.strip_prefix(b"refs/heads/")
                                } else if raw.starts_with(b"--tags") {
                                    reference.name.strip_prefix(b"refs/tags/")
                                } else if raw.starts_with(b"--remotes") {
                                    reference.name.strip_prefix(b"refs/remotes/")
                                } else {
                                    None
                                };
                                output.revision(
                                    out,
                                    selectors.negative,
                                    name.unwrap_or(&reference.name),
                                )?;
                            }
                            Some(_) => revision(
                                repo,
                                out,
                                &if selectors.negative {
                                    selectors::invert(&reference.name)
                                } else {
                                    reference.name
                                },
                                symbolic,
                                quiet,
                                None,
                                &mut output,
                            )?,
                            None => output.revision(
                                out,
                                selectors.negative,
                                reference.id.to_string().as_bytes(),
                            )?,
                        }
                    }
                    continue;
                }
                Expansion::Operand => {}
            }
        }
        let operand = match (flags, raw) {
            (true, b"--symbolic") => {
                symbolic = Some(SymbolicName::AsGiven);
                false
            }
            (true, b"--default") => {
                fallback =
                    Some(os_bytes(args.next().ok_or("--default needs an argument")?)?.as_ref());
                false
            }
            (true, b"--prefix") => {
                prefix = Some(os_bytes(args.next().ok_or("--prefix needs an argument")?)?.as_ref());
                false
            }
            (true, b"--no-revs" | b"--revs-only" | b"--no-flags" | b"--flags" | b"--sq") => {
                match raw {
                    b"--no-revs" => output.no_revs = true,
                    b"--revs-only" => output.revs_only = true,
                    b"--no-flags" => output.no_flags = true,
                    b"--flags" => output.flags_only = true,
                    _ => output.sq = true,
                }
                false
            }
            (_, b"--") => {
                if !verify && output.paths() {
                    if !output.no_flags || !output.no_revs {
                        output.argument(out, b"--")?;
                    }
                    for path in args.by_ref() {
                        output.path(out, os_bytes(path)?.as_ref(), prefix)?;
                    }
                }
                break;
            }
            (true, b"-n") => {
                let n = args.next().ok_or("-n requires an argument")?;
                if !output.no_flags && !output.no_revs {
                    output.argument(out, raw)?;
                    output.argument(out, os_bytes(n)?.as_ref())?;
                }
                false
            }
            (true, raw) if raw.starts_with(b"--disambiguate=") => {
                for id in repo.disambiguate_prefix(&raw[b"--disambiguate=".len()..])? {
                    output.revision(out, false, id.to_string().as_bytes())?;
                }
                false
            }
            (true, b"--verify") => {
                verify = true;
                output.no_flags = true;
                false
            }
            (true, b"-q" | b"--quiet") => {
                quiet = true;
                false
            }
            (true, b"--short") => {
                verify = true;
                output.no_flags = true;
                short = Some(None);
                false
            }
            (true, b"--abbrev-ref") => {
                symbolic = Some(SymbolicName::Abbreviated {
                    strict: warn_ambiguous_refs(repo),
                });
                false
            }
            (true, b"--abbrev-ref=strict" | b"--abbrev-ref=loose") => {
                symbolic = Some(SymbolicName::Abbreviated {
                    strict: raw == b"--abbrev-ref=strict",
                });
                false
            }
            (true, b"--symbolic-full-name") => {
                symbolic = Some(SymbolicName::Full);
                false
            }
            (true, b"--end-of-options") => {
                flags = false;
                if !verify && output.paths() && (!output.no_flags || !output.no_revs) {
                    output.argument(out, raw)?;
                }
                false
            }
            (true, b"--path-format=absolute") => {
                path_format = Some(PathFormat::Absolute);
                false
            }
            (true, b"--path-format=relative") => {
                path_format = Some(PathFormat::Relative);
                false
            }
            (true, b"--path-format") => return Err("--path-format requires an argument".into()),
            (true, raw) if raw.starts_with(b"--path-format=") => {
                return Err(format!(
                    "unknown argument to --path-format: {}",
                    BStr::new(&raw[14..])
                )
                .into());
            }
            (true, b"--show-toplevel") => {
                let path = repo
                    .work_dir()
                    .ok_or("this operation must be run in a work tree")?;
                if matches!(path_format, Some(PathFormat::Relative)) {
                    write_query_path(out, directory, path, true, true)?;
                } else {
                    write_path(out, path)?;
                }
                false
            }
            (true, b"--absolute-git-dir") => {
                write_path(out, &git)?;
                false
            }
            (true, b"--git-dir") => {
                if let Some(format) = path_format {
                    write_query_path(
                        out,
                        directory,
                        &git,
                        matches!(format, PathFormat::Relative),
                        false,
                    )?;
                } else if let Some(spelling) = &git_spelling {
                    out.write_all(&git_path_bytes(spelling)?)?;
                    writeln!(out)?;
                } else if git == directory {
                    writeln!(out, ".")?;
                } else {
                    write_path(out, &git)?;
                }
                false
            }
            (true, b"--shared-index-path") => {
                if let Some(name) = repo.shared_index_name()? {
                    write_git_path(repo, directory, worktree, path_format, &name, None, out)?;
                }
                false
            }
            (true, b"--git-common-dir") => {
                let relative = match path_format {
                    Some(PathFormat::Relative) => true,
                    Some(PathFormat::Absolute) => false,
                    None => {
                        worktree.is_some_and(|root| common.starts_with(root)) || common == directory
                    }
                };
                if path_format.is_some() {
                    write_query_path(out, directory, &common, relative, false)?;
                } else if let Some(spelling) = git_spelling.as_ref().filter(|_| git == common) {
                    out.write_all(&git_path_bytes(spelling)?)?;
                    writeln!(out)?;
                } else if relative {
                    out.write_all(&git_path_bytes(&relative_path(directory, &common))?)?;
                    writeln!(out)?;
                } else {
                    write_path(out, &common)?;
                }
                false
            }
            (true, b"--git-path") => {
                let path = args.next().ok_or("--git-path requires an argument")?;
                let path = os_bytes(path)?;
                let hooks = configured_hooks(repo, directory, overrides, path)?;
                write_git_path(repo, directory, worktree, path_format, path, hooks, out)?;
                false
            }
            (true, b"--show-superproject-working-tree") => {
                if let Some(root) = repo.superproject_worktree()? {
                    write_path(out, &root)?;
                }
                false
            }
            (true, b"--show-cdup") => {
                if let Some(root) = worktree {
                    let prefix = directory.strip_prefix(root)?;
                    for _ in prefix.components() {
                        out.write_all(b"../")?;
                    }
                    writeln!(out)?;
                } else if let Some(root) = checkout.as_deref() {
                    write_path(out, root)?;
                }
                false
            }
            (true, b"--local-env-vars") => {
                write_local_env_vars(out)?;
                false
            }
            (true, b"--show-prefix") => {
                if let Some(value) = prefix {
                    out.write_all(value)?
                } else if worktree.is_some() {
                    let prefix = worktree_prefix(repo, directory)?;
                    if !prefix.is_empty() {
                        out.write_all(&prefix)?;
                        out.write_all(b"/")?;
                    }
                }
                writeln!(out)?;
                false
            }
            (true, b"--is-inside-work-tree") => {
                writeln!(out, "{}", worktree.is_some())?;
                false
            }
            (true, b"--is-inside-git-dir") => {
                writeln!(out, "{}", directory.starts_with(&git))?;
                false
            }
            (true, b"--is-bare-repository") => {
                writeln!(out, "{}", repo.is_bare())?;
                false
            }
            (true, b"--is-shallow-repository") => {
                writeln!(out, "{}", repo.is_shallow()?)?;
                false
            }
            (
                true,
                b"--show-object-format"
                | b"--show-object-format=storage"
                | b"--show-object-format=input"
                | b"--show-object-format=output",
            ) => {
                writeln!(out, "{}", repo.object_format_name())?;
                false
            }
            (true, value) if value.starts_with(b"--show-object-format=") => {
                return Err(format!(
                    "unknown mode for --show-object-format: {}",
                    BStr::new(&value[b"--show-object-format=".len()..])
                )
                .into());
            }
            (true, b"--show-ref-format") => {
                writeln!(out, "{}", repo.ref_format_name())?;
                false
            }
            (true, raw) if raw.starts_with(b"--short=") => {
                verify = true;
                output.no_flags = true;
                short = Some(Some(
                    describe_abbrev(std::str::from_utf8(&raw[8..])?)?.max(4),
                ));
                false
            }
            (true, raw) if raw.starts_with(b"--since=") || raw.starts_with(b"--after=") => {
                let date = std::str::from_utf8(
                    raw.strip_prefix(b"--since=")
                        .or_else(|| raw.strip_prefix(b"--after="))
                        .unwrap_or_default(),
                )?;
                let seconds = crate::history_cli::history_date(date)?;
                output.flag(out, format!("--max-age={seconds}").as_bytes())?;
                false
            }
            (true, raw) if raw.starts_with(b"--until=") || raw.starts_with(b"--before=") => {
                let date = std::str::from_utf8(
                    raw.strip_prefix(b"--until=")
                        .or_else(|| raw.strip_prefix(b"--before="))
                        .unwrap_or_default(),
                )?;
                let seconds = crate::history_cli::history_date(date)?;
                output.flag(out, format!("--min-age={seconds}").as_bytes())?;
                false
            }
            (true, raw) if raw.starts_with(b"-") => {
                if !verify || raw != b"-" {
                    output.flag(out, raw)?;
                }
                false
            }
            _ => true,
        };
        if operand {
            let first = !saw_revision;
            saw_revision = true;
            // A range that names no revisions may still be a path, such as
            // `../` or `a..b` in the directory the command runs in.
            let mut unresolved = false;
            match repo.range_set(raw).and_then(|range| match range {
                Some(set) => Ok(Some(set)),
                None => repo.parent_set(raw),
            }) {
                Ok(Some(set)) => {
                    for term in set {
                        let negative = term.exclude ^ selectors.negative;
                        if let Some(mode) = symbolic {
                            let name = if negative {
                                selectors::invert(&term.name)
                            } else {
                                term.name
                            };
                            revision(repo, out, &name, Some(mode), quiet, None, &mut output)?;
                        } else {
                            output.revision(out, negative, term.id.to_string().as_bytes())?;
                        }
                    }
                    continue;
                }
                Err(rgit_core::Error::Store(cause))
                    if matches!(
                        cause.as_ref(),
                        rgit_core::store::Error::MissingRef(_)
                            | rgit_core::store::Error::InvalidRef(_)
                    ) =>
                {
                    // `--verify` takes one revision and never a range, so Git
                    // does not name the operand it could not resolve.
                    if verify {
                        if quiet {
                            return Ok(1);
                        }
                        return Err("Needed a single revision".into());
                    }
                    if has_separator {
                        return Err(format!("bad revision '{}'", BStr::new(raw)).into());
                    }
                    unresolved = true;
                }
                Err(e) => return Err(e.into()),
                Ok(None) => {}
            }
            let inverted;
            let operand = if selectors.negative && !verify {
                inverted = selectors::invert(raw);
                &inverted[..]
            } else {
                raw
            };
            if verify {
                candidates.push(raw);
                continue;
            }
            if !unresolved {
                let Err(error) = revision(repo, out, operand, symbolic, quiet, None, &mut output)
                else {
                    continue;
                };
                let Some(rgit_core::Error::Store(cause)) = error.downcast_ref::<rgit_core::Error>()
                else {
                    return Err(error);
                };
                if !matches!(
                    cause.as_ref(),
                    rgit_core::store::Error::MissingRef(_)
                        | rgit_core::store::Error::InvalidRef(_)
                        | rgit_core::store::Error::Unsupported("revision syntax")
                        | rgit_core::store::Error::Limit("revision ancestry")
                        | rgit_core::store::Error::Malformed(
                            "Path is absent from the tree" | "missing commit parent"
                        )
                ) {
                    return Err(error);
                }
                if has_separator {
                    return Err(format!("bad revision '{}'", BStr::new(raw)).into());
                }
            }
            {
                // The default revision precedes the paths it stands in for.
                if first && let Some(name) = fallback.take() {
                    revision(repo, out, name, symbolic, quiet, None, &mut output)?;
                }
                if !output.paths() {
                    break;
                }
                let path = RevOutput::prefixed(raw, prefix)?;
                output.argument(out, &path)?;
                if let Some(pos) = raw.iter().position(|&c| c == b':')
                    && pos != 0
                {
                    return Err(format!(
                        "path '{}' does not exist in '{}'",
                        BStr::new(&raw[pos + 1..]),
                        BStr::new(&raw[..pos])
                    )
                    .into());
                }
                let inside = worktree.is_some();
                let took_prefix = matches!(path, Cow::Owned(_));
                let lookup = below_prefix(&path, took_prefix, directory, worktree);
                if operand_path_exists(repo, directory, inside, &lookup)? {
                    for arg in args.by_ref() {
                        let path = RevOutput::prefixed(os_bytes(arg)?, prefix)?;
                        output.argument(out, &path)?;
                        if path.starts_with(b"-") {
                            check_implicit_path(repo, directory, &path)?;
                        }
                        let took_prefix = matches!(path, Cow::Owned(_));
                        let lookup = below_prefix(&path, took_prefix, directory, worktree);
                        if !path.iter().any(|b| b"*?[".contains(b))
                            && !operand_path_exists(repo, directory, inside, &lookup)?
                        {
                            return Err(format!(
                                "{}: no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally.",
                                BStr::new(&path)
                            )
                            .into());
                        }
                    }
                    break;
                }
                return Err(format!("ambiguous argument '{}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'", BStr::new(raw)).into());
            }
        }
    }
    if !saw_revision && let Some(raw) = fallback {
        if verify {
            candidates.push(raw)
        } else {
            revision(repo, out, raw, symbolic, quiet, None, &mut output)?
        }
    }
    if verify {
        if let [raw] = candidates.as_slice() {
            if let Err(error) = revision(repo, out, raw, symbolic, quiet, short, &mut output) {
                if let Some(rgit_core::Error::Other(cause)) =
                    error.downcast_ref::<rgit_core::Error>()
                    && cause.is::<rgit_core::rev_list::RevisionError>()
                {
                    if quiet {
                        return Ok(128);
                    }
                    return Err(error);
                }
                if !error.is::<rgit_core::Error>()
                    || matches!(
                        error.downcast_ref::<rgit_core::Error>(),
                        Some(rgit_core::Error::Io(_))
                    )
                {
                    return Err(error);
                }
                if quiet {
                    return Ok(1);
                }
                return Err("Needed a single revision".into());
            }
        } else {
            if quiet {
                return Ok(1);
            }
            return Err("Needed a single revision".into());
        }
    }
    Ok(0)
}

/// Git resolves `hooks` beneath `core.hooksPath` when it is configured.
/// Returns the interpolated directory and the rest of the path after `hooks`.
fn configured_hooks<'a>(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    path: &'a [u8],
) -> Result<Option<(Vec<u8>, &'a [u8])>> {
    let Some(rest) = path
        .strip_prefix(b"hooks")
        .filter(|rest| rest.is_empty() || rest.starts_with(b"/"))
    else {
        return Ok(None);
    };
    let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
    let Some(value) = settings
        .iter()
        .rev()
        .find(|setting| {
            let entry = &setting.entry;
            entry.section.as_ref() == b"core"
                && entry.subsection.is_none()
                && entry.name == b"hookspath"
        })
        .and_then(|setting| setting.entry.value.as_deref())
    else {
        return Ok(None);
    };
    let value = if value.starts_with(b"~/") {
        git_path_bytes(&rgit_core::store::config_stack::interpolate_path(
            value,
            rgit_core::store::config_stack::home().as_deref(),
        )?)?
        .into_owned()
    } else {
        value.to_vec()
    };
    Ok(Some((value, rest)))
}

fn write_git_path(
    repo: &Repository,
    directory: &Path,
    worktree: Option<&Path>,
    format: Option<PathFormat>,
    path: &[u8],
    hooks: Option<(Vec<u8>, &[u8])>,
    out: &mut impl Write,
) -> Result<()> {
    if let Some((hooks, rest)) = &hooks
        && format.is_none()
    {
        // Git appends the rest of the path to the configured spelling.
        let relative = git_relative(&crate::native_path(hooks)?);
        if relative && let Some(root) = worktree.filter(|&root| root != directory) {
            let up = relative_path(directory, root);
            let up = git_path_bytes(&up)?;
            out.write_all(&up)?;
            if !up.ends_with(b"/") {
                out.write_all(b"/")?;
            }
        }
        out.write_all(hooks)?;
        out.write_all(rest)?;
        writeln!(out)?;
        return Ok(());
    }
    let hooks_path = hooks
        .as_ref()
        .map(|(hooks, rest)| -> Result<_> {
            let suffix = rest.strip_prefix(b"/").unwrap_or(rest);
            Ok((crate::native_path(hooks)?, suffix))
        })
        .transpose()?;
    let override_key = match path {
        b"index" => Some(("GIT_INDEX_FILE", &b""[..])),
        b"info/grafts" => Some(("GIT_GRAFT_FILE", &b""[..])),
        b"objects" => Some(("GIT_OBJECT_DIRECTORY", &b""[..])),
        path => path
            .strip_prefix(b"objects/")
            .map(|suffix| ("GIT_OBJECT_DIRECTORY", suffix)),
    };
    let override_path = hooks_path.or_else(|| {
        override_key.and_then(|(var, suffix)| {
            rgit_core::environment::var_os(var)
                .filter(|value| !value.is_empty())
                .map(|value| (PathBuf::from(value), suffix))
        })
    });
    // Default output retains the spelling supplied by the environment.
    if format.is_none()
        && let Some((value, suffix)) = &override_path
    {
        if git_relative(value)
            && let Some(root) = worktree.filter(|&root| root != directory)
        {
            out.write_all(&git_path_bytes(&relative_path(directory, root))?)?;
            out.write_all(b"/")?;
        }
        let raw: &[u8] = os_bytes(value.as_os_str())?.as_ref();
        out.write_all(raw)?;
        if !suffix.is_empty() {
            if !raw.ends_with(b"/") {
                out.write_all(b"/")?;
            }
            out.write_all(suffix)?;
        }
        writeln!(out)?;
        return Ok(());
    }
    let relative_override = override_path.as_ref().map(|(value, _)| git_relative(value));
    let (base, suffix) = if let Some((value, suffix)) = override_path {
        let base = if git_relative(&value) {
            worktree.unwrap_or(directory).join(value)
        } else {
            value
        };
        (base, (!suffix.is_empty()).then_some(suffix))
    } else {
        let root = dunce::canonicalize(repo.git_path_root(path))?;
        let base = if format.is_none()
            && (root == directory || worktree.is_some_and(|worktree| root.starts_with(worktree)))
        {
            relative_path(directory, &root)
        } else {
            root
        };
        (base, Some(path))
    };
    let mut bytes = Vec::new();
    if base != Path::new(".") || suffix.is_none() {
        bytes.extend_from_slice(&git_path_bytes(&base)?);
        if suffix.is_some() && !bytes.ends_with(b"/") {
            bytes.push(b'/');
        }
    }
    if let Some(suffix) = suffix {
        bytes.extend_from_slice(suffix);
    }
    if let Some(format) = format {
        let path = crate::native_path(&bytes)?;
        // Git resolves (and so normalizes) a relative result only when the
        // path was spelled relatively: a relative override or hooks path, a
        // git directory found inside its worktree, or the git directory
        // itself. A linked worktree's git directory and absolute overrides
        // are already absolute, so their relative spelling stays verbatim.
        let git = dunce::canonicalize(repo.git_dir())?;
        let relative_spelling = match relative_override {
            Some(relative) => relative && worktree.is_some(),
            None => {
                worktree.is_some_and(|root| git.starts_with(root)) || directory == repo.git_dir()
            }
        };
        let path = if matches!(format, PathFormat::Absolute) || relative_spelling {
            let path = normalize_git_path(&path);
            reject_file_ancestors(&path)?;
            path
        } else {
            path
        };
        return write_query_path(
            out,
            directory,
            &path,
            matches!(format, PathFormat::Relative),
            false,
        );
    }
    out.write_all(&bytes)?;
    writeln!(out)?;
    Ok(())
}

/// Git resolves these paths forgivingly: a missing tail is fine, but an
/// existing non-directory before the last component makes the path invalid.
fn reject_file_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("Invalid path '{}': Not a directory", path.display()).into());
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Git treats a path as absolute when it starts with a directory separator or,
/// on Windows, a drive prefix. Rust's `is_relative` also requires a drive on
/// Windows, so `/dev/null` would otherwise be joined onto the current drive.
fn git_relative(path: &Path) -> bool {
    !path.has_root()
        && !matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        )
}

fn normalize_git_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(component),
        }
    }
    normalized
}

fn revision(
    repo: &Repository,
    out: &mut impl Write,
    raw: &[u8],
    symbolic: Option<SymbolicName>,
    quiet: bool,
    short: Option<Option<usize>>,
    output: &mut RevOutput,
) -> Result<()> {
    let (excluded, raw) = raw
        .strip_prefix(b"^")
        .map_or((false, raw), |name| (true, name));
    let expanded = repo.expand_revision(raw)?;
    let raw = expanded.as_ref();
    let name = raw
        .split(|&byte| matches!(byte, b'^' | b'~'))
        .next()
        .unwrap_or(raw);
    if warn_ambiguous_refs(repo)
        && (!quiet || symbolic.is_some())
        && repo.ambiguous_revision_shorthand(name)?
    {
        if !quiet {
            diagnostic!("warning: refname '{}' is ambiguous.", BStr::new(name));
        }
        if symbolic.is_some() && name == raw {
            diagnostic!("error: refname '{}' is ambiguous", BStr::new(name));
            return Ok(());
        }
    }
    if let Some(symbolic) = symbolic {
        let name = match symbolic {
            SymbolicName::AsGiven => {
                repo.resolve(BStr::new(raw))?;
                Some(raw.to_vec())
            }
            SymbolicName::Full => repo.revision_full_ref(raw)?,
            SymbolicName::Abbreviated { strict } => {
                repo.revision_short_ref_with_mode(raw, strict)?
            }
        };
        if let Some(name) = name {
            output.revision(out, excluded, &name)?;
        }
    } else {
        let id = match rgit_core::ObjectId::from_hex(raw) {
            Ok(id) if id.kind() == repo.object_hash() => id,
            _ => repo.resolve(BStr::new(raw))?,
        };
        if let Some(length) = short {
            let view = match &mut output.abbreviations {
                Some(view) => view,
                None => output.abbreviations.insert(repo.abbreviations(length)?),
            };
            let name = view.abbreviate_to(id, length)?;
            output.revision(out, excluded, name.as_bytes())?;
        } else {
            output.revision(out, excluded, id.to_string().as_bytes())?;
        }
    }
    Ok(())
}

fn warn_ambiguous_refs(repo: &Repository) -> bool {
    repo.config_bytes("core.warnambiguousrefs")
        .is_none_or(|value| {
            ![b"false".as_slice(), b"no", b"off", b"0", b""]
                .iter()
                .any(|word| value.eq_ignore_ascii_case(word))
        })
}

fn write_query_path(
    out: &mut impl Write,
    from: &Path,
    to: &Path,
    relative: bool,
    trailing_slash: bool,
) -> Result<()> {
    let path = if relative {
        relative_path(from, to)
    } else {
        to.to_path_buf()
    };
    let bytes = git_path_bytes(&path)?;
    out.write_all(&bytes)?;
    if (trailing_slash || relative && path == Path::new(".")) && !bytes.ends_with(b"/") {
        out.write_all(b"/")?;
    }
    writeln!(out)?;
    Ok(())
}

fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let mut common = from;
    let mut result = PathBuf::new();
    while !to.starts_with(common) {
        let Some(parent) = common.parent() else {
            return to.to_path_buf();
        };
        common = parent;
        result.push("..");
    }
    if let Ok(suffix) = to.strip_prefix(common) {
        result.push(suffix);
    }
    if result.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        result
    }
}

/// The committer of an implicit reflog entry: the configured identity, with
/// `rgit <rgit@localhost>` for a missing name or email.
fn implicit_identity(repo: &Repository, now: i64) -> Result<rgit_core::write::Signature> {
    let value = |variable: &str, key: &str, default: &[u8]| -> Result<Vec<u8>> {
        Ok(match rgit_core::environment::var_os(variable) {
            Some(value) => os_bytes(&value)?.to_vec(),
            None => repo.config_bytes(key).unwrap_or_else(|| default.to_vec()),
        })
    };
    crate::identity_from_values(
        "COMMITTER",
        now,
        Some(value("GIT_COMMITTER_NAME", "user.name", b"rgit")?),
        Some(value(
            "GIT_COMMITTER_EMAIL",
            "user.email",
            b"rgit@localhost",
        )?),
    )
}

fn symbolic_ref(repo: &Repository, out: &mut impl Write, args: &SymbolicRef) -> Result<u8> {
    let name = os_bytes(&args.name)?;
    if let Some(target) = args.target.as_deref().map(os_bytes).transpose()? {
        if args.delete {
            return Err("symbolic-ref -d accepts one name".into());
        }
        // Like Git, a HEAD switch is logged without `-m` when
        // core.logAllRefUpdates is `always` or true, or unset in a worktree
        // repository, or when HEAD already has a log (PWR-504).
        let log_all = if repo
            .config_bytes("core.logallrefupdates")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"always"))
        {
            true
        } else {
            repo.config_bool("core.logallrefupdates")?
                .unwrap_or(!repo.is_bare())
        };
        // An existing HEAD log is always appended to, even when
        // core.logAllRefUpdates is false, as in Git.
        let logged =
            name == b"HEAD" && (log_all || !repo.reflog(BStr::new(b"HEAD"), 1)?.1.is_empty());
        let implicit = (args.reason.is_none() && logged).then(OsString::new);
        let log = args
            .reason
            .as_ref()
            .or(implicit.as_ref())
            .map(|reason| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs()
                    .try_into()?;
                // An implicit entry never requires a configured identity:
                // like `switch`, it falls back to rgit's reflog identity.
                let committer = if args.reason.is_none() {
                    implicit_identity(repo, now)?
                } else {
                    identity(repo, "COMMITTER", now)?
                };
                Ok::<_, Box<dyn std::error::Error>>(RefLog {
                    committer,
                    message: os_bytes(reason)?.to_vec(),
                })
            })
            .transpose()?;
        repo.edit_symbolic_ref(name, Some(target), log.as_ref())?;
    } else if args.delete {
        if name == b"HEAD" {
            return Err("deleting 'HEAD' is not allowed".into());
        }
        repo.edit_symbolic_ref(name, None, None)?;
    } else {
        match repo.symbolic_reference_with_mode(name, args.short, !args.no_recurse) {
            Ok(Some(target)) => {
                out.write_all(&target)?;
                writeln!(out)?;
            }
            Ok(None) if args.quiet => return Ok(1),
            Ok(None) => return Err(format!("ref {name} is not a symbolic ref").into()),
            Err(rgit_core::Error::Store(error))
                if matches!(*error, rgit_core::store::Error::RefCycle) =>
            {
                return Err(format!("No such ref: {name}").into());
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(0)
}

fn check_ignore(
    repo: &Repository,
    directory: &Path,
    out: &mut impl Write,
    args: &CheckIgnore,
) -> Result<u8> {
    if args.nul && !args.stdin
        || args.non_matching && !args.verbose
        || args.quiet && (args.verbose || args.paths.len() > 1)
        || args.stdin && !args.paths.is_empty()
        || !args.stdin && args.paths.is_empty()
    {
        return Err("invalid check-ignore pathname or output options".into());
    }
    let query = repo.metadata_query(!args.no_index)?;
    let prefix = worktree_prefix(repo, directory)?;
    let mut matched = false;
    paths(&args.paths, args.stdin, args.nul, |arg| {
        let path = normalize(repo, &prefix, arg)?;
        let rule = query
            .check_ignore(&path)?
            .filter(|rule| args.verbose || rule.ignored);
        matched |= rule.is_some();
        if args.quiet || rule.is_none() && !args.non_matching {
            return Ok(());
        }
        if args.verbose {
            let (source, line, pattern) =
                rule.as_ref()
                    .map_or((&[][..], String::new(), &[][..]), |rule| {
                        (
                            rule.source.as_slice(),
                            rule.line.to_string(),
                            rule.pattern.as_slice(),
                        )
                    });
            let separator = if args.nul { 0 } else { b':' };
            let full_source;
            let source = if source == b"info/exclude" {
                let root = repo
                    .work_dir()
                    .ok_or("missing worktree for ignore source")?;
                let common = repo.common_dir();
                let base = if common == root.join(".git") {
                    PathBuf::from(".git")
                } else {
                    common.to_path_buf()
                };
                full_source = base.join("info/exclude");
                git_path_bytes(&full_source)?
            } else {
                Cow::Borrowed(source)
            };
            field(out, &source, separator)?;
            out.write_all(line.as_bytes())?;
            out.write_all(&[separator])?;
            out.write_all(pattern)?;
            out.write_all(&[if args.nul { 0 } else { b'\t' }])?;
        }
        let ending = if args.nul { 0 } else { b'\n' };
        field(out, arg, ending)?;
        out.flush()?;
        Ok(())
    })?;
    Ok(u8::from(!matched))
}

fn check_attr(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &[OsString],
) -> Result<u8> {
    let mut all = false;
    let mut nul = false;
    let mut stdin = false;
    let mut cached = false;
    let mut separator = None;
    let mut positional = Vec::new();
    let mut source = match rgit_core::store::discover::Selection::explicit_attr_source() {
        Some(value) => Some(value),
        None => rgit_core::environment::var_os("GIT_ATTR_SOURCE")
            .map(|arg| os_bytes(&arg).map(|bytes| bytes.to_vec()))
            .transpose()?,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if separator.is_none() {
            let raw: &[u8] = os_bytes(arg)?.as_ref();
            match raw {
                b"-az" | b"-za" => {
                    all = true;
                    nul = true;
                    continue;
                }
                b"-a" | b"--all" => {
                    all = true;
                    continue;
                }
                b"-z" => {
                    nul = true;
                    continue;
                }
                b"--stdin" => {
                    stdin = true;
                    continue;
                }
                b"--source" => {
                    source = Some(
                        os_bytes(args.next().ok_or("--source requires a tree-ish")?)?.to_vec(),
                    );
                    continue;
                }
                _ if raw.starts_with(b"--source=") => {
                    source = Some(raw[b"--source=".len()..].to_vec());
                    continue;
                }
                b"--cached" => {
                    cached = true;
                    continue;
                }
                b"--" => {
                    separator = Some(positional.len());
                    continue;
                }
                raw if raw.starts_with(b"-") => return Err("unknown check-attr option".into()),
                _ => {}
            }
        }
        positional.push(arg.clone());
    }
    let split = separator.unwrap_or(if stdin {
        positional.len()
    } else {
        usize::from(!all)
    });
    if all && split != 0 || !all && split == 0 || split > positional.len() {
        return Err("check-attr requires attribute names or --all".into());
    }
    let (attrs, path_args) = positional.split_at(split);
    if stdin != path_args.is_empty() {
        return Err("check-attr requires pathname arguments or --stdin".into());
    }
    let names = operands(attrs)?;
    let names: Vec<&[u8]> = names.iter().map(|name| name.as_ref()).collect();
    let prefix = if repo.work_dir().is_some() {
        worktree_prefix(repo, directory)?
    } else {
        Vec::new()
    };
    let settings = repo.config_stack(directory, None, true, overrides)?;
    let mut query = repo
        .metadata_query(cached || source.is_none())?
        .attribute_sources(&settings, source.as_deref().map(BStr::new), cached)?;
    paths(path_args, stdin, nul, |arg| {
        let relative = if arg.is_empty() { b"." } else { arg };
        let mut path = normalize(repo, &prefix, relative)?;
        let last = relative
            .rsplit(|&byte| byte == b'/' || cfg!(windows) && byte == b'\\')
            .next()
            .unwrap_or_default();
        if matches!(last, b"" | b"." | b"..") && path != b"." && !path.ends_with(b"/") {
            path.push(b'/');
        }
        for (name, value) in query.check_attributes(&path, &names, all)? {
            field(out, arg, if nul { 0 } else { b':' })?;
            if !nul {
                out.write_all(b" ")?;
            }
            out.write_all(&name)?;
            out.write_all(if nul { b"\0" } else { b": " })?;
            out.write_all(match &value {
                Attribute::Set => b"set",
                Attribute::Unset => b"unset",
                Attribute::Unspecified => b"unspecified",
                Attribute::Value(value) => value,
            })?;
            out.write_all(&[if nul { 0 } else { b'\n' }])?;
        }
        out.flush()?;
        Ok(())
    })?;
    Ok(0)
}

fn normalize(repo: &Repository, prefix: &[u8], path: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    let normalized: Vec<u8> = path
        .iter()
        .map(|&byte| if byte == b'\\' { b'/' } else { byte })
        .collect();
    #[cfg(windows)]
    let path = normalized.as_slice();
    if path.starts_with(b"/") || cfg!(windows) && path.get(1) == Some(&b':') {
        let root = git_path_bytes(repo.work_dir().ok_or("absolute path without a worktree")?)?;
        let (prefix, relative) = path
            .split_at_checked(root.len())
            .ok_or("pathname is outside the repository")?;
        if prefix != root.as_ref() && !(cfg!(windows) && prefix.eq_ignore_ascii_case(&root)) {
            return Err("pathname is outside the repository".into());
        }
        if relative.iter().all(|&byte| byte == b'/') {
            return Ok(b".".to_vec());
        }
        let relative = relative
            .strip_prefix(b"/")
            .ok_or("pathname is outside the repository")?;
        repo_relative(&[], BStr::new(relative))
    } else {
        repo_relative(prefix, BStr::new(path))
    }
}

fn paths(
    args: &[OsString],
    stdin: bool,
    nul: bool,
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if stdin {
        let delimiter = if nul { 0 } else { b'\n' };
        let mut input = crate::runner::stdin();
        let mut line = Vec::new();
        while input.read_until(delimiter, &mut line)? != 0 {
            if line.last() == Some(&delimiter) {
                line.pop();
            }
            if nul {
                visit(&line)?;
            } else {
                visit(&decode_path_line(&line)?)?;
            }
            line.clear();
        }
    } else {
        for arg in args {
            visit(os_bytes(arg)?)?;
        }
    }
    Ok(())
}

fn field(out: &mut impl Write, raw: &[u8], ending: u8) -> Result<()> {
    if ending == 0 {
        write_entry_path(out, raw, true, false)?;
    } else {
        let mut encoded = Vec::new();
        write_entry_path(&mut encoded, raw, false, false)?;
        encoded.pop();
        out.write_all(&encoded)?;
        out.write_all(&[ending])?;
    }
    Ok(())
}

#[derive(Args)]
pub struct RepoArgs {
    #[command(subcommand)]
    action: RepoAction,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum RepoAction {
    /// Print repository metadata keys and values.
    Info(RepoInfo),
    /// Summarize references, reachable objects and their sizes.
    Structure {
        /// Output format (table, lines, or nul).
        #[arg(long, overrides_with_all = ["nul", "format"])]
        format: Option<String>,
        /// Use NUL-terminated records.
        #[arg(short = 'z', overrides_with = "format")]
        nul: bool,
        /// Report progress on long walks.
        #[arg(long, overrides_with = "no_progress")]
        progress: bool,
        #[arg(long)]
        no_progress: bool,
    },
}

#[derive(Args)]
struct RepoInfo {
    #[arg(long)]
    all: bool,
    #[arg(long)]
    keys: bool,
    #[arg(short = 'z', overrides_with = "format")]
    nul: bool,
    #[arg(long)]
    format: Option<String>,
    names: Vec<String>,
}

fn repo_info(
    repo: &Repository,
    directory: &Path,
    args: &RepoArgs,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let args = match &args.action {
        RepoAction::Info(args) => args,
        RepoAction::Structure {
            format,
            nul,
            progress,
            no_progress,
        } => {
            use std::io::IsTerminal;
            let format = format
                .as_deref()
                .unwrap_or(if *nul { "nul" } else { "table" });
            let progress = *progress
                || (!*no_progress && !crate::runner::captured() && io::stderr().is_terminal());
            return repo_structure(repo, format, progress, out, err);
        }
    };
    const KEYS: [&str; 8] = [
        "layout.bare",
        "layout.shallow",
        "object.format",
        "path.commondir.absolute",
        "path.commondir.relative",
        "path.gitdir.absolute",
        "path.gitdir.relative",
        "references.format",
    ];
    if args.keys && (args.all || !args.names.is_empty()) {
        return Err("--keys cannot be used with a <key> or --all".into());
    }
    if args.all && !args.names.is_empty() {
        return Err("--all and <key> cannot be used together".into());
    }
    let nul = match args.format.as_deref() {
        Some("nul") => true,
        Some("lines") => false,
        None => args.nul,
        Some(other) => return Err(format!("invalid format '{other}'").into()),
    };
    let names = if args.all || args.keys {
        KEYS.to_vec()
    } else {
        args.names.iter().map(String::as_str).collect()
    };
    let mut code = 0;
    for name in names {
        if !KEYS.contains(&name) {
            writeln!(err, "error: key '{name}' not found")?;
            code = 255;
            continue;
        }
        out.write_all(name.as_bytes())?;
        if !args.keys {
            out.write_all(if nul { b"\n" } else { b"=" })?;
            match name {
                "layout.bare" => write!(out, "{}", repo.is_bare())?,
                "layout.shallow" => write!(out, "{}", repo.is_shallow()?)?,
                "object.format" => write!(out, "{}", repo.object_format_name())?,
                "references.format" => write!(out, "{}", repo.ref_format_name())?,
                _ => {
                    let path = if name.starts_with("path.gitdir.") {
                        repo.git_dir()
                    } else {
                        repo.common_dir()
                    };
                    let path = dunce::canonicalize(path)?;
                    if name.ends_with(".relative") {
                        if directory == path {
                            out.write_all(b"./")?;
                        } else {
                            out.write_all(&git_path_bytes(&relative_path(directory, &path))?)?;
                        }
                    } else {
                        out.write_all(&git_path_bytes(&path)?)?;
                    }
                }
            }
        }
        out.write_all(if nul { b"\0" } else { b"\n" })?;
    }
    Ok(code)
}

fn repo_structure(
    repo: &Repository,
    format: &str,
    progress: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    const TYPES: [&str; 4] = ["Commits", "Trees", "Blobs", "Tags"];
    const REFS: [&str; 4] = ["Branches", "Tags", "Remotes", "Others"];
    let separators = match format {
        "table" => None,
        "lines" => Some(('=', '\n')),
        "nul" => Some(('\n', '\0')),
        _ => return Err(format!("invalid format '{format}'").into()),
    };
    let mut reported = false;
    let start = std::time::Instant::now();
    let mut next = 2;
    let stats = repo.packed_structure_with_progress(|count| {
        if progress && start.elapsed().as_secs() >= next {
            write!(err, "Counting objects: {count}\r")?;
            err.flush()?;
            reported = true;
            next = start.elapsed().as_secs() + 1;
        }
        Ok(())
    })?;
    if reported {
        writeln!(
            err,
            "Counting objects: {}, done.",
            stats.counts.iter().sum::<u64>()
        )?;
    }
    let groups = [
        ("Count", "count", stats.counts),
        ("Inflated size", "inflated_size", stats.inflated),
        ("Disk size", "disk_size", stats.disk),
    ];
    if let Some((sep, end)) = separators {
        for (name, value) in REFS.iter().zip(stats.references) {
            let key = name.to_ascii_lowercase();
            write!(out, "references.{key}.count{sep}{value}{end}")?;
        }
        for (_, field, values) in groups {
            for (name, value) in TYPES.iter().zip(values) {
                let key = name.to_ascii_lowercase();
                write!(out, "objects.{key}.{field}{sep}{value}{end}")?;
            }
        }
        let mut maximum =
            |name: &str, field, (value, id): (u64, rgit_core::ObjectId)| -> io::Result<()> {
                let key = name.to_ascii_lowercase();
                write!(
                    out,
                    "objects.{key}.{field}{sep}{value}{end}objects.{key}.{field}_oid{sep}{id}{end}"
                )
            };
        for (name, largest) in TYPES.iter().zip(stats.largest) {
            maximum(name, "max_size", largest)?;
        }
        maximum("commits", "max_parents", stats.parents)?;
        maximum("trees", "max_entries", stats.entries)?;
        return Ok(0);
    }

    let mut table = StructureTable::default();
    table.heading("* References");
    table.value("  * Count", stats.references.iter().sum(), false);
    for (name, count) in REFS.iter().zip(stats.references) {
        table.value(&format!("    * {name}"), count, false);
    }
    table.heading("");
    table.heading("* Reachable objects");
    for (label, field, values) in groups {
        let bytes = field != "count";
        let total = values
            .iter()
            .try_fold(0u64, |a, &b| a.checked_add(b))
            .ok_or("object size total overflow")?;
        table.value(&format!("  * {label}"), total, bytes);
        for (name, value) in TYPES.iter().zip(values) {
            table.value(&format!("    * {name}"), value, bytes);
        }
    }
    table.heading("");
    table.heading("* Largest objects");
    for (index, name) in TYPES.iter().enumerate() {
        table.heading(&format!("  * {name}"));
        table.maximum("Maximum size", stats.largest[index], true);
        if index == 0 {
            table.maximum("Maximum parents", stats.parents, false);
        } else if index == 1 {
            table.maximum("Maximum entries", stats.entries, false);
        }
    }
    table.render(out)?;
    Ok(0)
}

#[derive(Default)]
struct StructureTable {
    rows: Vec<(String, String, String)>,
    notes: Vec<rgit_core::ObjectId>,
}

impl StructureTable {
    fn heading(&mut self, label: &str) {
        self.rows
            .push((label.to_owned(), String::new(), String::new()));
    }

    fn value(&mut self, label: &str, number: u64, bytes: bool) {
        let (value, unit) = if bytes && number > 1024 {
            // Git 2.56 truncates GiB to hundredths but rounds MiB and KiB.
            let size = if number > 1 << 30 {
                let fraction = ((number & ((1 << 30) - 1)) * 100) >> 30;
                format!("{}.{fraction:02} GiB", number >> 30)
            } else {
                humanize_bytes(number)
            };
            let (value, unit) = size.split_once(' ').unwrap_or((&size, ""));
            (value.to_string(), unit.to_string())
        } else if !bytes && number >= 1000 {
            let mut scale = 1_000u64;
            let mut unit = "k";
            for next in ["M", "G", "T", "P", "E"] {
                if number / scale < 1000 {
                    break;
                }
                scale *= 1000;
                unit = next;
            }
            let hundredths =
                (u128::from(number) + u128::from(scale / 200)) / u128::from(scale / 100);
            (
                format!("{}.{:02}", hundredths / 100, hundredths % 100),
                unit.to_owned(),
            )
        } else {
            (number.to_string(), if bytes { "B" } else { "" }.to_owned())
        };
        self.rows.push((label.to_owned(), value, unit));
    }

    fn maximum(&mut self, label: &str, (value, id): (u64, rgit_core::ObjectId), bytes: bool) {
        let mut label = format!("    * {label:<15}");
        if !id.is_null() {
            self.notes.push(id);
            label.push_str(&format!(" [{}]", self.notes.len()));
        }
        self.value(&label, value, bytes);
    }

    fn render(self, out: &mut impl Write) -> io::Result<()> {
        let mut digits = self.rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
        let units = self.rows.iter().map(|r| r.2.len()).max().unwrap_or(0);
        if digits + 1 + units < "Value".len() {
            digits = "Value".len() - units;
        }
        let width = digits + 1 + units;
        writeln!(out, "| Repository structure      | {:<width$} |", "Value")?;
        writeln!(out, "| ------------------------- | {} |", "-".repeat(width))?;
        for (label, value, unit) in self.rows {
            writeln!(out, "| {label:<25} | {value:>digits$} {unit:<units$} |")?;
        }
        if !self.notes.is_empty() {
            writeln!(out)?;
            for (i, id) in self.notes.iter().enumerate() {
                writeln!(out, "[{}] {id}", i + 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod structure_tests {
    use super::StructureTable;

    #[test]
    fn git_2561_structure_gib_truncates_lower_units_round() {
        let mut table = StructureTable::default();
        for number in [2_650_858_725, 1_054_800, 1_030] {
            table.value("size", number, true);
        }
        let cells: Vec<_> = table
            .rows
            .iter()
            .map(|(_, value, unit)| (value.as_str(), unit.as_str()))
            .collect();
        assert_eq!(cells, [("2.46", "GiB"), ("1.01", "MiB"), ("1.01", "KiB")]);
    }
}
