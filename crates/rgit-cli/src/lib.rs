#![forbid(unsafe_code)]

mod runner;
pub use runner::{RunOutput, RunRequest, run_in_process};

// Checkout reports successful branch creation and conflict recreation on
// stderr. Scope suppression to that handler, never the hook or error report.
thread_local! {
    static QUIET_CHECKOUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Some commands emit diagnostics below the handler that owns the output
// stream. Keep these ordered with direct writes and the final exit report.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if !crate::QUIET_CHECKOUT.get() {
            let _ = writeln!(crate::runner::Stderr, $($arg)*);
        }
    }};
}

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{
    ArgGroup, Args, Command as ClapCommand, CommandFactory, FromArgMatches, Parser, Subcommand,
    builder::{PathBufValueParser, TypedValueParser},
};
use rgit_core::dates::parse_date;
use rgit_core::transport::{
    self, CloneOptions, FetchOptions, HttpCredential, Lease, Options, PullPolicy, PushOptions,
    PushRef, PushStatus, SshCredential, TagDifference,
};
use rgit_core::write::{
    AmendRequest, CommitRequest, EmptyMode, HistoryAction, HistoryKind, HistoryOutcome,
    InitOptions, LocalRepository, ObjectFormat, RebaseOptions, RefFormat, ResetMode, Signature,
    SwitchTarget,
};
use rgit_core::{BStr, GraphLimits, Repository};

mod blame_cli;
mod column;
mod commit_cli;
mod config_cli;
mod credential_cli;
mod daily;
mod diagnostics;
mod diff_cli;
mod ergonomics_cli;
mod external_git;
mod external_ssh;
mod fast_io;
mod global;
mod help_cli;
mod history_cli;
mod interactive;
mod investigation;
mod log_graph;
mod log_trailers;
mod maintenance;
mod maintenance_cli;
mod merge_cli;
mod metadata_cli;
mod pack_plumbing_cli;
mod patch_cli;
mod plumbing_cli;
mod porcelain_v2;
mod power_cli;
mod pretty;
mod query_cli;
mod ref_format;
mod scalar_cli;
mod server_cli;
mod shared_args;
mod signing_cli;
mod sparse_cli;
mod status_cli;
mod submodule_cli;
mod terminal;
mod tree_plumbing_cli;
mod url_parse_cli;
mod worktree_cli;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Restore the CLI's direct I/O error for writes to a closed stdout pipe.
/// Keep file, transport and all other core failures on their normal paths.
fn stdout_result<T>(result: std::result::Result<T, rgit_core::Error>) -> Result<T> {
    match result {
        Err(rgit_core::Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => Err(e.into()),
        other => Ok(other?),
    }
}

#[derive(Parser)]
#[command(
    name = "rgit",
    version,
    about = "An experimental rewrite of Git using Rust.",
    after_help = "Bomb-guard global options (default ON; overrides are UNSAFE on untrusted repos):\n  --bomb-guard-max-entries=<n>       Raise/lower logical tree-entry cap (default 4000000)\n  --bomb-guard-max-write-bytes=<sz>  Raise/lower projected write-byte cap (default 32G)\n  --unsafe-disable-bomb-guard        UNSAFE: disable entry, write-size, and free-space guards",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(flatten)]
    options: CliOptions,
    #[command(subcommand)]
    command: Command,
}

// Clap builds these options in a separate frame before registering subcommands.
#[derive(Args)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct CliOptions {
    /// Run in this directory. Repeated -C options resolve in order.
    #[arg(short = 'C', default_value = ".", global = true, value_parser = PathBufValueParser::new().map(PathBuf::into_boxed_path))]
    directory: Box<Path>,
    /// Set a protected Git configuration value (key=value).
    #[arg(short = 'c', value_name = "KEY=VALUE")]
    config_overrides: Vec<OsString>,
    #[arg(short = 'p', long, overrides_with = "no_pager")]
    paginate: bool,
    #[arg(short = 'P', long, overrides_with = "paginate")]
    no_pager: bool,
    /// Suppress advice in status and add output.
    #[arg(long)]
    no_advice: bool,
    #[arg(long, global = true)]
    no_replace_objects: bool,
    #[arg(long)]
    glob_pathspecs: bool,
    #[arg(long)]
    noglob_pathspecs: bool,
    #[arg(long)]
    literal_pathspecs: bool,
    #[arg(long)]
    icase_pathspecs: bool,
}

const COMMAND_SIZE_BUDGET: usize = if cfg!(windows) { 32 } else { 24 };
const CLI_SIZE_BUDGET: usize = if cfg!(windows) { 112 } else { 104 };

// Split clap’s generated builders by command family. Defer the top-level
// argument builders so their frames are used after command registration.
#[derive(Subcommand)]
#[command(defer = true)]
enum Command {
    #[command(flatten)]
    TreePlumbing(tree_plumbing_cli::TreePlumbingCommand),
    #[command(flatten)]
    Workflow(WorkflowCommand),
    #[command(flatten)]
    Transport(TransportCommand),
    #[command(flatten)]
    History(history_cli::HistoryCommand),
    #[command(flatten)]
    Daily(daily::DailyCommand),
    #[command(flatten)]
    Signing(signing_cli::SigningCommand),
    #[command(flatten)]
    Power(power_cli::PowerCommand),
    #[command(flatten)]
    Core(CoreCommand),
    #[command(flatten)]
    Worktrees(worktree_cli::WorktreeRoot),
    #[command(flatten)]
    Maintenance(maintenance::MaintenanceCommand),
    #[command(flatten)]
    Transfer(TransferCommand),
    #[command(flatten)]
    Metadata(query_cli::MetadataCommand),
    #[command(flatten)]
    MetadataQuery(query_cli::MetadataQuery),
    #[command(flatten)]
    Object(plumbing_cli::ObjectCommand),
    #[command(flatten)]
    ObjectTools(plumbing_cli::ObjectToolsCommand),
    #[command(flatten)]
    PackPlumbing(pack_plumbing_cli::PackPlumbing),
    #[command(flatten)]
    Patch(patch_cli::PatchCommand),
    #[command(flatten)]
    Listing(ergonomics_cli::ListingCommand),
    #[command(flatten)]
    Investigation(investigation::InvestigationCommand),
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

// Keep direct top-level commands in their own flattened family so Command's
// root augment_subcommands frame stays small while every family registers.
#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum CoreCommand {
    /// List, create, delete or rename branches.
    Branch(Box<QuietArgs<ergonomics_cli::BranchArgs>>),
    /// Switch branches or check out a commit.
    Switch(Box<SwitchArgs>),
    /// Reset HEAD, optionally replacing the index and working files.
    Reset(Box<ResetArgs>),
    /// Manage the sparse worktree projection.
    SparseCheckout {
        #[command(subcommand)]
        action: Box<sparse_cli::SparseCheckout>,
    },
    /// Remove unreachable loose objects.
    Prune(Box<maintenance_cli::PruneArgs>),
    /// Inspect staged and unstaged changes without refreshing the index.
    Status(Box<status_cli::StatusArgs>),
    /// Show staged or unstaged changes, without invoking external diff drivers.
    Diff(Box<diff_cli::DiffArgs>),
    /// Find best common ancestors, or test whether one commit is an ancestor.
    MergeBase(Box<MergeBaseArgs>),
    /// Reuse recorded conflict resolutions.
    Rerere(Box<RerereArgs>),
    /// List reachable commits and objects.
    RevList(Box<history_cli::RevList>),
}

// Register this family in a sibling of MetadataCommand. The root builder
// stays on the stack while each flattened family's builder runs.
#[derive(Subcommand)]
#[command(defer = true)]
enum TransferCommand {
    UploadArchive(Box<server_cli::ArchiveArgs>),
    UploadPack(Box<server_cli::UploadArgs>),
    ReceivePack(Box<server_cli::ReceiveArgs>),
    HttpBackend(Box<server_cli::HttpBackendArgs>),
    FetchPack(Box<server_cli::FetchPackArgs>),
    Credential(Box<credential_cli::PlumbingArgs>),
    CredentialStore(Box<credential_cli::StoreArgs>),
    CredentialCache(Box<credential_cli::CacheArgs>),
    FastImport(Box<fast_io::Import>),
    FastExport(Box<fast_io::Export>),
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
#[command(group(ArgGroup::new("merge_base_mode").args(["is_ancestor", "octopus", "independent", "fork_point"])))]
struct MergeBaseArgs {
    #[arg(short = 'a', long, conflicts_with_all = ["is_ancestor", "independent", "fork_point"])]
    all: bool,
    #[arg(long)]
    is_ancestor: bool,
    #[arg(long)]
    octopus: bool,
    #[arg(long)]
    independent: bool,
    #[arg(long)]
    fork_point: bool,
    commits: Vec<OsString>,
}

impl MergeBaseArgs {
    fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self::default();
        let mut mode_set = false;
        for arg in rest {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                args.commits.push(arg.clone());
                continue;
            }
            match s {
                "-a" | "--all" => {
                    if args.all || args.is_ancestor || args.independent || args.fork_point {
                        return None;
                    }
                    args.all = true;
                }
                "--is-ancestor" => {
                    if mode_set || args.all {
                        return None;
                    }
                    mode_set = true;
                    args.is_ancestor = true;
                }
                "--octopus" => {
                    if mode_set {
                        return None;
                    }
                    mode_set = true;
                    args.octopus = true;
                }
                "--independent" => {
                    if mode_set || args.all {
                        return None;
                    }
                    mode_set = true;
                    args.independent = true;
                }
                "--fork-point" => {
                    if mode_set || args.all {
                        return None;
                    }
                    mode_set = true;
                    args.fork_point = true;
                }
                _ => return None,
            }
        }
        Some(args)
    }
}

#[derive(Args)]
struct RerereArgs {
    #[command(flatten)]
    autoupdate: RerereAutoupdate,
    #[command(subcommand)]
    action: Option<RerereCommand>,
}

/// `--[no-]rerere-autoupdate`: whether replayed resolutions are staged.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
struct RerereAutoupdate {
    #[arg(long, overrides_with = "no_rerere_autoupdate")]
    rerere_autoupdate: bool,
    #[arg(long, overrides_with = "rerere_autoupdate")]
    no_rerere_autoupdate: bool,
}

impl RerereAutoupdate {
    fn choice(self) -> Option<bool> {
        if self.rerere_autoupdate {
            Some(true)
        } else if self.no_rerere_autoupdate {
            Some(false)
        } else {
            None
        }
    }
}

/// The `--[no-]rerere-autoupdate` choice, or else `rerere.autoUpdate` from
/// the full configuration stack, including `-c` overrides.
fn rerere_autoupdate_setting(cli: &Cli) -> Result<Option<bool>> {
    if let Some(choice) = rerere_autoupdate(&cli.command) {
        return Ok(Some(choice));
    }
    let relevant = matches!(
        cli.command,
        Command::Core(CoreCommand::Rerere(_))
            | Command::Workflow(
                WorkflowCommand::Merge(_)
                    | WorkflowCommand::CherryPick(_)
                    | WorkflowCommand::Revert(_)
                    | WorkflowCommand::Rebase(_)
                    | WorkflowCommand::Commit(_)
            )
    );
    if !relevant {
        return Ok(None);
    }
    let directory = cli.options.directory.to_path_buf();
    // Commands that cannot discover a repository report that themselves.
    let Ok(repo) = Repository::discover_integration(&directory) else {
        return Ok(None);
    };
    let settings = repo.config_stack(&directory, None, true, &cli.options.config_overrides)?;
    Ok(settings
        .iter()
        .rev()
        .find(|setting| {
            rgit_core::store::config_stack::matches_key(&setting.entry, b"rerere.autoupdate")
                .unwrap_or(false)
        })
        .map(|setting| setting.entry.boolean())
        .transpose()?)
}

fn rerere_autoupdate(command: &Command) -> Option<bool> {
    match command {
        Command::Core(CoreCommand::Rerere(args)) => args.autoupdate.choice(),
        Command::Workflow(WorkflowCommand::Merge(args)) => args.autoupdate.choice(),
        Command::Workflow(WorkflowCommand::CherryPick(args) | WorkflowCommand::Revert(args)) => {
            args.recovery.autoupdate.choice()
        }
        Command::Workflow(WorkflowCommand::Rebase(args)) => args.recovery.autoupdate.choice(),
        Command::Transport(TransportCommand::Pull(args)) => args.merge.autoupdate.choice(),
        _ => None,
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
enum RerereCommand {
    Status,
    Diff,
    Remaining,
    Clear,
    Forget {
        #[arg(required = true)]
        paths: Vec<OsString>,
    },
    Gc,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum WorkflowCommand {
    /// Integrate one commit or resume a stopped merge.
    Merge(Box<MergeArgs>),
    /// Apply commits in the order given.
    CherryPick(Box<ReplayArgs>),
    /// Reverse commits in the order given.
    Revert(Box<ReplayArgs>),
    /// Edit one commit and replay its linear descendants.
    History(Box<HistoryEditArgs>),
    /// Replay commits onto another base.
    Rebase(Box<RebaseArgs>),
    /// Replay commits onto a new base in memory without touching the worktree.
    Replay(Box<ReplayCmdArgs>),
    /// Create an empty repository (experimental; never reinitializes).
    #[command(visible_alias = "init-db")]
    Init(Box<InitArgs>),
    /// Manage the reference store.
    Refs {
        #[command(subcommand)]
        action: RefsCommand,
    },
    /// Switch branches or restore paths.
    Checkout(Box<QuietArgs<ergonomics_cli::CheckoutArgs>>),
    /// Stage paths selected by pathspecs, including globs and magic (experimental).
    Add(Box<ergonomics_cli::AddArgs>),
    /// Stage paths selected by pathspecs (alias for add).
    Stage(Box<ergonomics_cli::AddArgs>),
    /// Record the index as a new commit on HEAD (experimental).
    Commit(Box<CommitArgs>),
}

#[derive(Subcommand)]
#[command(defer = true)]
enum TransportCommand {
    /// Materialize missing objects reachable from a revision in a partial clone.
    Backfill(Box<BackfillArgs>),
    /// List references advertised by a repository.
    LsRemote(Box<LsRemoteArgs>),
    /// Clone into a new directory.
    Clone(Box<CloneArgs>),
    /// Fetch branches and tags without updating the worktree.
    Fetch(Box<FetchArgs>),
    /// Fetch a remote branch, then integrate it with an explicit policy.
    Pull(Box<PullArgs>),
    /// Push branch or tag updates.
    Push(Box<PushArgs>),
    /// Send selected refs directly to a repository.
    SendPack(Box<PushArgs>),
    /// Refresh the static ref and pack advertisements.
    UpdateServerInfo {
        #[arg(short = 'f', long)]
        force: bool,
    },
}

// Keep argument construction out of the top-level parser frame using boxed sibling groups.
#[derive(Args)]
struct PullArgs {
    #[command(flatten)]
    policy: Box<PullPolicyArgs>,
    #[command(flatten)]
    fetch: Box<PullFetchArgs>,
    #[command(flatten)]
    merge: Box<PullMergeArgs>,
    remote: Option<OsString>,
    #[arg(requires = "remote")]
    branch: Option<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct PullPolicyArgs {
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseArg,
    #[arg(long)]
    set_upstream: bool,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="20", overrides_with = "no_log")]
    log: Option<usize>,
    #[arg(long, overrides_with = "log")]
    no_log: bool,
    #[command(flatten)]
    recursion: submodule_cli::Recursion,
    #[arg(long, overrides_with_all = ["ff", "no_ff"])]
    ff_only: bool,
    #[arg(long, overrides_with_all = ["ff_only", "no_ff"])]
    ff: bool,
    #[arg(long, overrides_with_all = ["ff_only", "ff"])]
    no_ff: bool,
    #[arg(long, overrides_with = "rebase")]
    no_rebase: bool,
    #[arg(long, overrides_with = "no_rebase")]
    rebase: bool,
    #[arg(long, overrides_with = "no_autostash")]
    autostash: bool,
    #[arg(long, overrides_with = "autostash")]
    no_autostash: bool,
}

#[derive(Args)]
#[group(skip)]
struct PullFetchArgs {
    #[arg(long)]
    all: bool,
    #[arg(short = 'a', long)]
    append: bool,
    #[arg(short = 'f', long)]
    force: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long, conflicts_with = "unshallow")]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    deepen: Option<u32>,
    #[arg(long)]
    unshallow: bool,
    #[arg(long)]
    update_shallow: bool,
    #[arg(short = 't', long, overrides_with = "no_tags")]
    tags: bool,
    #[arg(long, overrides_with = "tags")]
    no_tags: bool,
    #[arg(short = 'p', long, overrides_with = "no_prune")]
    prune: bool,
    #[arg(long, overrides_with = "prune")]
    no_prune: bool,
    #[arg(long, overrides_with = "no_progress")]
    progress: bool,
    #[arg(long, overrides_with = "progress")]
    no_progress: bool,
}

#[derive(Args)]
#[group(skip)]
struct PullMergeArgs {
    #[command(flatten)]
    stat: shared_args::StatToggleArgs,
    #[arg(long)]
    allow_unrelated_histories: bool,
    #[arg(long, overrides_with = "no_commit")]
    commit: bool,
    #[arg(long, overrides_with = "commit")]
    no_commit: bool,
    #[arg(short = 'e', long, overrides_with = "no_edit")]
    edit: bool,
    #[arg(long, overrides_with = "edit")]
    no_edit: bool,
    #[arg(long, overrides_with = "no_squash")]
    squash: bool,
    #[arg(long, overrides_with = "squash")]
    no_squash: bool,
    #[arg(long, overrides_with = "no_signoff")]
    signoff: bool,
    #[arg(long, overrides_with = "signoff")]
    no_signoff: bool,
    #[arg(long, overrides_with = "verify")]
    no_verify: bool,
    #[arg(long, overrides_with = "no_verify")]
    verify: bool,
    #[arg(long, overrides_with = "no_verify_signatures")]
    verify_signatures: bool,
    #[arg(long, overrides_with = "verify_signatures")]
    no_verify_signatures: bool,
    #[command(flatten)]
    autoupdate: RerereAutoupdate,
    #[command(flatten)]
    strategy: StrategyArgs,
}

#[derive(Args)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct QuietArgs<T: Args> {
    #[arg(short, long)]
    quiet: bool,
    #[command(flatten)]
    args: T,
}

#[derive(Args)]
#[command(group(ArgGroup::new("merge_action").args(["target", "resume", "abort","quit"])))]
#[command(group(ArgGroup::new("merge_policy").args(["ff_only", "no_ff", "ff"])))]
#[command(group(ArgGroup::new("merge_start")
    .args(["squash", "signoff", "no_signoff", "no_commit", "allow_unrelated_histories",
        "verify_signatures", "no_verify_signatures", "ff_only", "no_ff", "ff", "commit", "file", "name"])
    .multiple(true).conflicts_with_all(["resume", "abort", "quit"])))]
struct MergeArgs {
    // Sibling builders bound clap's debug stack use even as flags are added.
    #[command(flatten)]
    options: MergeOptions,
    #[command(flatten)]
    verify: MergeVerifyArgs,
    #[command(flatten)]
    policy: MergePolicyArgs,
    #[command(flatten)]
    message: Box<MergeMessageArgs>,
    #[command(flatten)]
    action: MergeActionArgs,
    #[command(flatten)]
    autoupdate: RerereAutoupdate,
    #[command(flatten)]
    strategy: StrategyArgs,
}

#[derive(Args)]
#[group(skip)]
struct MergeActionArgs {
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseArg,
    #[arg(long = "continue")]
    resume: bool,
    #[arg(long)]
    abort: bool,
    #[arg(long, conflicts_with_all = ["no_ff", "messages"])]
    squash: bool,
    target: Vec<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct MergeOptions {
    #[arg(long, overrides_with = "no_progress")]
    progress: bool,
    #[arg(long)]
    no_overwrite_ignore: bool,
    /// Progress output is already disabled.
    #[arg(long)]
    no_progress: bool,
    #[arg(long, overrides_with = "no_signoff")]
    signoff: bool,
    #[arg(long, overrides_with = "signoff")]
    no_signoff: bool,
    /// Use the generated message. This is already the noninteractive default.
    #[arg(long)]
    no_edit: bool,
    #[arg(long)]
    quit: bool,
    #[arg(long)]
    no_commit: bool,
}

#[derive(Args)]
#[group(skip)]
struct MergeVerifyArgs {
    #[arg(long)]
    allow_unrelated_histories: bool,
    #[arg(long)]
    no_verify: bool,
    #[arg(long, overrides_with = "no_verify_signatures")]
    verify_signatures: bool,
    #[arg(long, overrides_with = "verify_signatures")]
    no_verify_signatures: bool,
}

#[derive(Args)]
#[group(skip)]
struct MergePolicyArgs {
    #[arg(long)]
    ff_only: bool,
    #[arg(long)]
    no_ff: bool,
    #[arg(long)]
    ff: bool,
    #[arg(long, overrides_with = "no_commit")]
    commit: bool,
}

#[derive(Args)]
#[group(skip)]
struct MergeMessageArgs {
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "20", overrides_with = "no_log")]
    log: Option<usize>,
    #[arg(long, overrides_with = "log")]
    no_log: bool,
    #[command(flatten)]
    stat: shared_args::StatToggleArgs,
    #[arg(short = 'F', long = "file", conflicts_with = "squash")]
    file: Option<PathBuf>,
    #[arg(short = 'm', long = "message", conflicts_with = "abort")]
    messages: Vec<OsString>,
}

/// `-s` and `-X` for merge; `-X` alone for the replaying commands.
#[derive(Args)]
#[group(skip)]
struct StrategyArgs {
    #[arg(short = 's', long = "strategy", value_name = "STRATEGY")]
    name: Option<OsString>,
    #[command(flatten)]
    options: StrategyOptionArgs,
}

#[derive(Args)]
#[group(skip)]
struct StrategyOptionArgs {
    #[arg(short = 'X', long = "strategy-option", value_name = "OPTION")]
    values: Vec<OsString>,
}

impl StrategyOptionArgs {
    fn parse(&self) -> Result<rgit_core::write::StrategyOptions> {
        let values = self
            .values
            .iter()
            .map(|value| os_bytes(value).map(AsRef::<[u8]>::as_ref))
            .collect::<Result<Vec<_>>>()?;
        Ok(rgit_core::write::StrategyOptions::parse(values)?)
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ReplayRefActionArg {
    Print,
    Update,
}

#[derive(Args)]
#[command(group(ArgGroup::new("replay_mode").required(true).args(["onto", "advance"])))]
struct ReplayCmdArgs {
    #[arg(long, value_name = "NEWBASE")]
    onto: Option<OsString>,
    #[arg(long, value_name = "BRANCH", conflicts_with = "contained")]
    advance: Option<OsString>,
    #[arg(long)]
    contained: bool,
    #[arg(long, value_enum, default_value = "print")]
    ref_action: ReplayRefActionArg,
    #[arg(required = true)]
    ranges: Vec<OsString>,
}

#[derive(Args)]
struct InitArgs {
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long)]
    bare: bool,
    #[arg(short = 'b', long, value_name = "NAME")]
    initial_branch: Option<OsString>,
    #[arg(long, value_name = "FORMAT")]
    object_format: Option<String>,
    #[arg(long,num_args=0..=1,require_equals=true,default_missing_value="group")]
    shared: Option<String>,
    #[arg(long, alias = "ref-storage-format", value_enum)]
    ref_format: Option<RefFormatArg>,
    /// Distinct id: `directory` is the global `-C` argument.
    #[arg(value_name = "DIRECTORY")]
    target: Option<PathBuf>,
}

#[derive(Args)]
struct SwitchArgs {
    #[arg(short, long)]
    quiet: bool,
    #[command(flatten)]
    selection: ergonomics_cli::BranchSelection,
    #[command(flatten)]
    recursion: submodule_cli::Recursion,
    #[arg(long, conflicts_with_all = ["create", "force_create", "detach", "orphan", "merge", "track"])]
    ignore_other_worktrees: bool,
    #[arg(long, conflicts_with_all = ["create", "detach", "orphan"])]
    force_create: Option<OsString>,
    #[arg(short = 'm', long, conflicts_with = "discard_changes")]
    merge: bool,
    #[arg(short = 'c', long, conflicts_with = "detach")]
    create: Option<OsString>,
    #[arg(short = 'd', long)]
    detach: bool,
    /// Switch to a new unborn branch, removing the tracked files.
    #[arg(long, value_name = "new-branch", conflicts_with_all = ["create", "detach"])]
    orphan: Option<OsString>,
    /// Discard local changes to tracked files.
    #[arg(short = 'f', long = "discard-changes", visible_alias = "force")]
    discard_changes: bool,
    target: Option<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("reset_mode").args(["soft", "mixed", "hard", "keep","merge"])))]
struct ResetArgs {
    #[arg(short, long)]
    quiet: bool,
    #[command(flatten)]
    file: PathspecFile,
    #[command(flatten)]
    recursion: submodule_cli::Recursion,
    #[arg(
        short,
        long,
        overrides_with = "no_patch",
        conflicts_with = "reset_mode"
    )]
    patch: bool,
    #[command(flatten)]
    no_patch: shared_args::NoPatchToggleArg,
    #[arg(long)]
    soft: bool,
    #[arg(long)]
    mixed: bool,
    #[arg(long)]
    hard: bool,
    #[arg(long)]
    merge: bool,
    #[arg(short='N',long,conflicts_with_all=["soft","hard","keep","merge","patch"])]
    intent_to_add: bool,
    /// Reset the index, preserving local edits on unchanged paths.
    #[arg(long)]
    keep: bool,
    #[arg(value_name = "REVISION_OR_PATH")]
    operands: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
struct CommitArgs {
    // Build the selection and message arguments in separate clap frames.
    #[command(flatten)]
    options: Box<CommitOptions>,
    #[command(flatten)]
    input: Box<commit_cli::Input>,
    #[command(flatten)]
    preview: Box<CommitPreviewArgs>,
    #[arg(long, overrides_with = "no_allow_empty")]
    allow_empty: bool,
    #[command(flatten)]
    quiet: shared_args::QuietArg,
}

#[derive(Args)]
#[group(skip)]
struct CommitPreviewArgs {
    #[arg(long)]
    dry_run: bool,
    #[arg(long, overrides_with = "long")]
    short: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "v1", require_equals = true)]
    porcelain: Option<String>,
    #[arg(long, overrides_with = "short")]
    long: bool,
    #[arg(long, overrides_with = "no_branch")]
    branch: bool,
    #[arg(long, overrides_with = "branch")]
    no_branch: bool,
    #[command(flatten)]
    nul: shared_args::NulLongArg,
    #[arg(short = 'u', long, num_args = 0..=1, default_missing_value = "all", require_equals = false)]
    untracked_files: Option<String>,
    #[arg(long, overrides_with = "no_ahead_behind")]
    ahead_behind: bool,
    #[arg(long, overrides_with = "ahead_behind")]
    no_ahead_behind: bool,
    #[arg(long, overrides_with = "allow_empty")]
    no_allow_empty: bool,
    #[arg(long, overrides_with = "no_verify")]
    verify: bool,
}

#[derive(Args)]
#[group(skip)]
struct CommitOptions {
    #[command(flatten)]
    file: PathspecFile,
    #[arg(short = 'i', long, conflicts_with = "only")]
    include: bool,
    #[arg(short = 'o', long)]
    only: bool,
    #[arg(short = 'p', long, overrides_with = "no_patch")]
    patch: bool,
    #[command(flatten)]
    no_patch: shared_args::NoPatchToggleArg,
    #[arg(long)]
    interactive: bool,
    paths: Vec<OsString>,
    #[arg(short = 'n', long, overrides_with = "verify")]
    no_verify: bool,
    #[command(flatten)]
    signing: signing_cli::CommitSigning,
    #[arg(short = 'a', long)]
    all: bool,
    #[arg(long, conflicts_with_all = ["squash", "amend"])]
    fixup: Option<OsString>,
    #[arg(long, conflicts_with = "amend")]
    squash: Option<OsString>,
    #[arg(short = 'm', long = "message", value_name = "MSG")]
    messages: Vec<OsString>,
    #[arg(long)]
    amend: bool,
}

#[derive(Args)]
pub(crate) struct HistoryEditArgs {
    pub(crate) operation: Option<String>,
    pub(crate) revision: Option<OsString>,
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[arg(
        long = "ref-action",
        alias = "update-refs",
        value_parser = ["head", "branches"]
    )]
    pub(crate) ref_action: Option<String>,
    #[arg(short = 'm', long = "message", value_name = "MSG")]
    pub(crate) messages: Vec<OsString>,
    #[arg(long = "hunks", alias = "hunk", value_name = "SPEC")]
    pub(crate) hunks: Option<String>,
    #[arg(short = 'y', long = "yes", alias = "no-prompt")]
    pub(crate) yes: bool,
    pub(crate) paths: Vec<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("rebase_recovery").args(["resume", "skip", "abort", "quit", "edit_todo"])))]
struct RebaseArgs {
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseArg,
    #[arg(long)]
    no_verify: bool,
    #[command(flatten)]
    recovery: RecoveryArgs,
    #[command(flatten)]
    strategy: StrategyOptionArgs,
    #[arg(short, long, conflicts_with = "rebase_recovery")]
    interactive: bool,
    #[arg(long)]
    quit: bool,
    #[command(flatten)]
    signing: signing_cli::CommitSigning,
    #[arg(long)]
    edit_todo: bool,
    #[command(flatten)]
    backend: RebaseBackend,
    #[command(flatten)]
    replay: RebaseReplay,
    #[command(flatten)]
    selection: RebaseSelection,
    #[command(flatten)]
    empty_and_refs: RebaseEmptyAndRefs,
    #[arg(required_unless_present_any = ["root", "resume", "skip", "abort", "quit", "edit_todo", "interactive"], conflicts_with = "rebase_recovery", value_name = "UPSTREAM")]
    upstream_or_branch: Option<OsString>,
    #[arg(conflicts_with_all = ["root", "rebase_recovery"])]
    branch: Option<OsString>,
}

// Keep generated clap frames within the 256 KiB parser stack budget.
#[derive(Args)]
#[group(skip)]
struct RebaseBackend {
    #[arg(short = 'm', long, conflicts_with = "rebase_recovery")]
    merge: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    apply: bool,
    #[arg(
        short = 'f',
        long,
        alias = "no-ff",
        overrides_with = "ff",
        conflicts_with = "rebase_recovery"
    )]
    force_rebase: bool,
    #[arg(long, alias = "no-force-rebase", conflicts_with = "rebase_recovery")]
    ff: bool,
    #[arg(
        short = 'r',
        long,
        overrides_with = "no_rebase_merges",
        conflicts_with = "rebase_recovery"
    )]
    rebase_merges: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    no_rebase_merges: bool,
}

#[derive(Args)]
#[group(skip)]
struct RebaseReplay {
    #[arg(short = 'x', long, conflicts_with = "rebase_recovery")]
    exec: Vec<OsString>,
    #[arg(long, value_parser=["fix","strip"],conflicts_with_all=["rebase_recovery","interactive","merge","rebase_merges","exec","root","update_refs","autosquash"])]
    whitespace: Option<String>,
    #[arg(
        long,
        overrides_with = "no_signoff",
        conflicts_with = "rebase_recovery"
    )]
    signoff: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    no_signoff: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    trailer: Vec<OsString>,
    #[arg(
        long,
        overrides_with = "no_autostash",
        conflicts_with = "rebase_recovery"
    )]
    autostash: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    no_autostash: bool,
    #[command(flatten)]
    stat: shared_args::StatToggleArgs,
}

#[derive(Args)]
#[group(skip)]
struct RebaseSelection {
    #[arg(long,overrides_with="no_fork_point",conflicts_with_all=["root","rebase_recovery"])]
    fork_point: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    no_fork_point: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    onto: Option<OsString>,
    #[arg(long, conflicts_with = "rebase_recovery")]
    autosquash: bool,
    #[arg(
        long,
        overrides_with = "autosquash",
        conflicts_with = "rebase_recovery"
    )]
    no_autosquash: bool,
    #[arg(long, conflicts_with = "rebase_recovery")]
    root: bool,
}

#[derive(Args)]
#[group(skip)]
struct RebaseEmptyAndRefs {
    #[arg(
        long,
        overrides_with = "no_keep_empty",
        conflicts_with = "rebase_recovery"
    )]
    keep_empty: bool,
    #[arg(
        long,
        overrides_with = "keep_empty",
        conflicts_with = "rebase_recovery"
    )]
    no_keep_empty: bool,
    /// What to do with a commit that becomes empty: drop, keep or stop
    /// (`ask` is a deprecated synonym of stop).
    #[arg(
        long,
        value_name = "drop|keep|stop",
        conflicts_with = "rebase_recovery"
    )]
    empty: Option<OsString>,
    #[arg(
        long,
        overrides_with = "no_update_refs",
        conflicts_with = "rebase_recovery"
    )]
    update_refs: bool,
    #[arg(
        long,
        overrides_with = "update_refs",
        conflicts_with = "rebase_recovery"
    )]
    no_update_refs: bool,
}

#[derive(Args)]
struct BackfillArgs {
    #[command(flatten)]
    sparse: shared_args::SparseToggleArgs,
    revision: Option<OsString>,
}

#[derive(Args)]
struct LsRemoteArgs {
    #[command(flatten)]
    server: ServerOptions,
    #[arg(short = 'b', long = "branches", visible_alias = "heads")]
    heads: bool,
    #[arg(short = 't', long)]
    tags: bool,
    #[arg(long)]
    refs: bool,
    #[arg(long)]
    symref: bool,
    #[arg(long)]
    get_url: bool,
    #[arg(long)]
    exit_code: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long, value_name = "KEY")]
    sort: Vec<String>,
    remote: Option<OsString>,
    patterns: Vec<OsString>,
}

#[derive(Args)]
struct ServerOptions {
    /// Remote SSH upload service.
    #[arg(short = 'u', long, value_name = "PATH")]
    upload_pack: Option<OsString>,
    #[arg(short = 'o', long = "server-option")]
    values: Vec<OsString>,
}

impl ServerOptions {
    fn apply(&self, options: Options) -> Result<Options> {
        Self::apply_values(options, self.upload_pack.as_deref(), &self.values)
    }

    fn apply_values(
        mut options: Options,
        upload_pack: Option<&std::ffi::OsStr>,
        values: &[OsString],
    ) -> Result<Options> {
        options.upload_pack = upload_pack.map(os_bytes).transpose()?.map(|b| b.to_vec());
        options.server_options = values
            .iter()
            .map(|value| os_bytes(value).map(|bytes| bytes.to_vec()))
            .collect::<Result<_>>()?;
        Ok(options)
    }
}

#[derive(Args)]
struct ShallowCutArgs {
    #[arg(long)]
    shallow_since: Option<String>,
    #[arg(long)]
    shallow_exclude: Vec<OsString>,
}

impl ShallowCutArgs {
    fn since(&self) -> Result<Option<i64>> {
        self.shallow_since
            .as_deref()
            .map(history_cli::history_date)
            .transpose()
    }

    fn exclude(&self) -> Result<Vec<&[u8]>> {
        self.shallow_exclude
            .iter()
            .map(|value| os_bytes(value).map(AsRef::as_ref))
            .collect()
    }
}

// Keep clap's generated debug frames within the 256 KiB parser stack on x86_64.
#[derive(Args)]
#[group(skip)]
struct CloneSourceArgs {
    #[arg(short = 's', long)]
    shared: bool,
    #[arg(short = 'o', long)]
    origin: Option<OsString>,
    #[arg(short = 'c', long = "config", value_name = "KEY=VALUE")]
    config: Vec<OsString>,
    #[arg(long, conflicts_with_all = ["branch", "mirror"])]
    revision: Option<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct CloneServerArgs {
    #[arg(long, overrides_with = "no_reject_shallow")]
    reject_shallow: bool,
    #[arg(long, overrides_with = "reject_shallow")]
    no_reject_shallow: bool,
    #[arg(short = 'u', long, value_name = "PATH")]
    upload_pack: Option<OsString>,
    #[arg(long = "server-option")]
    server_options: Vec<OsString>,
}

#[derive(Args)]
struct CloneArgs {
    #[command(flatten)]
    source: CloneSourceArgs,
    #[command(flatten)]
    server: CloneServerArgs,
    #[command(flatten)]
    cut: ShallowCutArgs,
    #[command(flatten)]
    behavior: CloneBehaviorArgs,
    #[command(flatten)]
    selection: CloneSelectionArgs,
    #[command(flatten)]
    submodules: CloneSubmoduleArgs,
    #[command(flatten)]
    references: Box<CloneReferenceArgs>,
    #[command(flatten)]
    extra: Box<CloneExtraArgs>,
}

#[derive(Args)]
#[group(skip)]
struct CloneExtraArgs {
    #[arg(long, overrides_with = "no_progress")]
    _progress: bool,
    #[arg(long, overrides_with = "_progress")]
    no_progress: bool,
    #[arg(long = "no-tags")]
    _no_tags: bool,
    #[arg(long, overrides_with = "bare")]
    no_bare: bool,
    #[arg(long, overrides_with = "mirror")]
    no_mirror: bool,
    #[arg(short = 'j', long, value_name = "N")]
    _jobs: Option<usize>,
    #[arg(long = "object-format", value_name = "FORMAT")]
    _object_format: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct CloneBehaviorArgs {
    #[arg(long)]
    bare: bool,
    /// Copy all advertised refs into a bare repository.
    #[arg(long, conflicts_with_all = ["branch", "single_branch"])]
    mirror: bool,
    #[arg(short = 'n', long)]
    no_checkout: bool,
    /// Check out only files in the root directory.
    #[arg(long, overrides_with = "no_sparse")]
    sparse: bool,
    #[arg(long, overrides_with = "sparse")]
    no_sparse: bool,
    /// Copy local objects without sharing source inodes.
    #[arg(long = "no-hardlinks")]
    no_hardlinks: bool,
    #[arg(long)]
    depth: Option<NonZeroU32>,
    #[arg(long, overrides_with = "no_single_branch")]
    single_branch: bool,
    #[arg(long, overrides_with = "single_branch")]
    no_single_branch: bool,
    #[arg(short = 'l', long, overrides_with = "no_local")]
    local: bool,
    #[arg(long, overrides_with = "local")]
    no_local: bool,
}

#[derive(Args)]
#[group(skip)]
struct CloneSelectionArgs {
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseArg,
    #[arg(short = 'b', long)]
    branch: Option<OsString>,
    #[arg(long)]
    filter: Option<OsString>,
    #[arg(long)]
    bundle_uri: Option<String>,
    #[arg(long, value_enum, default_value = "files")]
    ref_format: RefFormatArg,
    remote: OsString,
    target: Option<PathBuf>,
}

#[derive(Args)]
#[group(skip)]
struct CloneSubmoduleArgs {
    /// Initialize and check out every submodule, recursively.
    #[arg(long, visible_alias = "recursive")]
    recurse_submodules: bool,
    #[arg(long, overrides_with = "no_shallow_submodules")]
    shallow_submodules: bool,
    /// Follow remote module branches instead of the recorded gitlinks.
    #[arg(long, overrides_with = "no_remote_submodules")]
    remote_submodules: bool,
    #[arg(long, overrides_with = "remote_submodules")]
    no_remote_submodules: bool,
    #[arg(long, overrides_with = "shallow_submodules")]
    no_shallow_submodules: bool,
}

#[derive(Args)]
#[group(skip)]
struct CloneReferenceArgs {
    /// Borrow objects from a local repository through alternates.
    #[arg(long, value_name = "repository")]
    reference: Vec<PathBuf>,
    /// Like --reference, but skip a repository that cannot be used.
    #[arg(long, value_name = "repository")]
    reference_if_able: Vec<PathBuf>,
    /// Copy borrowed objects and stop using the reference repositories.
    #[arg(long)]
    dissociate: bool,
}

#[derive(Args)]
// Keep clap's debug builders in sibling frames on small parser stacks.
struct FetchArgs {
    #[command(flatten)]
    policy: FetchPolicyArgs,
    #[command(flatten)]
    updates: FetchUpdateArgs,
    #[command(flatten)]
    extra: Box<FetchExtraArgs>,
}

#[derive(Args)]
#[group(skip)]
struct FetchExtraArgs {
    #[arg(long, overrides_with = "progress")]
    no_progress: bool,
    #[arg(long, overrides_with = "all")]
    no_all: bool,
    #[arg(long, overrides_with = "force")]
    no_force: bool,
    #[arg(short = 'P', long = "prune-tags", overrides_with = "no_prune_tags")]
    _prune_tags: bool,
    #[arg(long, overrides_with = "no_auto_gc")]
    _auto_gc: bool,
    #[arg(long, overrides_with = "_auto_gc")]
    no_auto_gc: bool,
    #[arg(long, overrides_with = "no_auto_maintenance")]
    _auto_maintenance: bool,
    #[arg(long, overrides_with = "_auto_maintenance")]
    no_auto_maintenance: bool,
    #[arg(long, overrides_with = "no_show_forced_updates")]
    _show_forced_updates: bool,
    #[arg(long, overrides_with = "_show_forced_updates")]
    no_show_forced_updates: bool,
    #[arg(short = '4', long, conflicts_with = "_ipv6")]
    _ipv4: bool,
    #[arg(short = '6', long, conflicts_with = "_ipv4")]
    _ipv6: bool,
}

#[derive(Args)]
#[group(skip)]
struct FetchPolicyArgs {
    #[arg(long)]
    atomic: bool,
    #[arg(long)]
    no_prune_tags: bool,
    #[arg(long)]
    progress: bool,
    #[arg(long)]
    refmap: Option<OsString>,
    #[arg(long,conflicts_with_all=["all","multiple"])]
    stdin: bool,
    /// Fetch the configured remotes that participate in default updates.
    #[arg(long, conflicts_with = "multiple")]
    all: bool,
    /// Treat every argument as a remote or remote group.
    #[arg(long)]
    multiple: bool,
    /// Keep existing FETCH_HEAD entries.
    #[arg(short = 'a', long)]
    append: bool,
    #[arg(long)]
    set_upstream: bool,
    #[arg(long, overrides_with = "no_porcelain")]
    porcelain: bool,
    #[arg(long, overrides_with = "porcelain")]
    no_porcelain: bool,
    #[arg(long)]
    dry_run: bool,
    /// Keep the downloaded pack (rgit always stores incoming packs).
    #[arg(short = 'k', long)]
    keep: bool,
    #[arg(short = 'f', long)]
    force: bool,
}

#[derive(Args)]
#[group(skip)]
struct FetchUpdateArgs {
    #[command(flatten)]
    recursion: submodule_cli::Recursion,
    #[command(flatten)]
    server: ServerOptions,
    #[command(flatten)]
    cut: ShallowCutArgs,
    #[arg(long, overrides_with = "no_prune")]
    prune: bool,
    #[arg(long, overrides_with = "prune")]
    no_prune: bool,
    #[arg(short = 't', long, overrides_with = "no_tags")]
    tags: bool,
    #[arg(short = 'n', long, overrides_with = "tags")]
    no_tags: bool,
    #[arg(long, conflicts_with = "unshallow")]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    deepen: Option<u32>,
    #[arg(long)]
    update_shallow: bool,
    #[arg(long)]
    unshallow: bool,
    #[arg(long)]
    filter: Option<OsString>,
    #[arg(long, overrides_with = "write_fetch_head")]
    no_write_fetch_head: bool,
    #[arg(long, overrides_with = "no_write_fetch_head")]
    write_fetch_head: bool,
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseCountArg,
    remote: Option<OsString>,
    refspecs: Vec<OsString>,
}

#[derive(Args)]
// Keep clap's debug builders in sibling frames on small parser stacks.
struct PushArgs {
    #[command(flatten)]
    policy: PushPolicyArgs,
    #[command(flatten)]
    updates: PushUpdateArgs,
}

#[derive(Args)]
#[group(skip)]
struct PushPolicyArgs {
    #[arg(long)]
    progress: bool,
    #[command(flatten)]
    quiet: shared_args::QuietArg,
    #[command(flatten)]
    verbose: shared_args::VerboseArg,
    /// Configure tracking for successfully pushed branches.
    #[arg(short = 'u', long)]
    set_upstream: bool,
    #[arg(long, requires = "remote")]
    stdin: bool,
    #[arg(long, visible_alias = "branches")]
    all: bool,
    #[arg(long)]
    mirror: bool,
    #[arg(long, overrides_with = "no_force_if_includes")]
    force_if_includes: bool,
    #[arg(long, overrides_with = "force_if_includes")]
    no_force_if_includes: bool,
    #[arg(long, num_args=0..=1, require_equals=true,default_missing_value="true",overrides_with="no_signed",value_parser=["true","false","if-asked"])]
    signed: Option<String>,
    #[arg(long, overrides_with = "signed")]
    no_signed: bool,
    #[arg(long,require_equals=true,value_parser=["no","check","on-demand"],overrides_with="no_recurse_submodules")]
    recurse_submodules: Option<String>,
    #[arg(long, overrides_with = "recurse_submodules")]
    no_recurse_submodules: bool,
    /// Remote SSH receive service.
    #[arg(long, value_name = "PATH")]
    receive_pack: Option<OsString>,
    #[arg(short = 'o', long = "push-option", visible_alias = "server-option")]
    push_options: Vec<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct PushUpdateArgs {
    #[arg(long)]
    no_verify: bool,
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(long)]
    porcelain: bool,
    #[arg(short = 'f', long)]
    force: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "")]
    force_with_lease: Vec<OsString>,
    #[arg(long)]
    delete: bool,
    #[arg(long, conflicts_with = "delete")]
    tags: bool,
    /// Update every pushed ref or none of them.
    #[arg(long)]
    atomic: bool,
    remote: Option<OsString>,
    refspecs: Vec<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("replay_action").required(true).args(["revisions", "resume", "skip", "abort","quit"])))]
#[command(args_override_self = true)]
struct ReplayArgs {
    #[arg(long, requires = "revisions")]
    ff: bool,
    #[arg(long)]
    quit: bool,
    #[arg(short = 'x', requires = "revisions")]
    record_origin: bool,
    #[arg(short = 's', long, requires = "revisions")]
    signoff: bool,
    #[arg(long, requires = "revisions")]
    allow_empty: bool,
    #[arg(long="strategy",value_parser=["ort","recursive"],requires="revisions")]
    strategy_name: Option<String>,
    #[command(flatten)]
    signing: signing_cli::CommitSigning,
    #[command(flatten)]
    recovery: RecoveryArgs,
    #[command(flatten)]
    strategy: StrategyOptionArgs,
    /// rgit never opens an editor for a replayed message; accepted for Git
    /// scripts that pass it to `revert`.
    #[arg(long)]
    no_edit: bool,
    /// Replay a merge relative to this 1-based parent.
    #[arg(
        short = 'm',
        long = "mainline",
        value_name = "PARENT-NUMBER",
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = ["resume", "skip", "abort"]
    )]
    mainline: Option<u32>,
    /// Update the index and worktree without committing.
    #[arg(short = 'n', long, conflicts_with_all = ["resume", "skip", "abort"])]
    no_commit: bool,
    /// What to do with a cherry-pick whose change is already in `HEAD`:
    /// drop it, keep it as an empty commit, or stop.
    #[arg(long, value_name = "drop|keep|stop")]
    empty: Option<OsString>,
    revisions: Vec<OsString>,
}

#[derive(Args)]
struct RecoveryArgs {
    #[command(flatten)]
    autoupdate: RerereAutoupdate,
    #[arg(long = "continue")]
    resume: bool,
    #[arg(long)]
    skip: bool,
    #[arg(long)]
    abort: bool,
}

impl RecoveryArgs {
    fn action(self) -> Option<HistoryAction> {
        if self.abort {
            Some(HistoryAction::Abort)
        } else if self.skip {
            Some(HistoryAction::Skip)
        } else if self.resume {
            Some(HistoryAction::Continue)
        } else {
            None
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
enum RefsCommand {
    /// Pack loose references or compact the reftable stack.
    Optimize(Box<maintenance::PackRefs>),
    /// Verify the reference database.
    Verify {
        #[arg(long = "strict")]
        _strict: bool,
        #[command(flatten)]
        verbose: shared_args::VerboseArg,
    },
    /// List references using the for-each-ref format engine.
    List(Box<plumbing_cli::ForEachRef>),
    /// Test whether an exact reference exists, including dangling symrefs.
    Exists(Box<RefExistsArgs>),
    Create(Box<plumbing_cli::CreateRef>),
    Delete(Box<plumbing_cli::DeleteRef>),
    Rename(Box<plumbing_cli::RenameRef>),
    /// Update references with compare-and-swap semantics.
    Update(Box<plumbing_cli::UpdateRef>),
    /// Convert refs and reflogs to a different backend.
    Migrate {
        #[arg(long, value_enum, alias = "ref-storage-format")]
        ref_format: RefFormatArg,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args)]
struct RefExistsArgs {
    name: OsString,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RefFormatArg {
    Files,
    Reftable,
}

impl From<RefFormatArg> for RefFormat {
    fn from(value: RefFormatArg) -> Self {
        match value {
            RefFormatArg::Files => Self::Files,
            RefFormatArg::Reftable => Self::Reftable,
        }
    }
}

fn normalize_args(input: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut command = None;
    let mut global_value = false;
    let mut flags = true;
    let mut ls_remote_short_help = None;
    let mut refreshed = false;
    let mut grep_positional = false;
    for (position, mut arg) in input.into_iter().enumerate() {
        if position == 0 || !flags {
            args.push(arg);
            continue;
        }
        if global_value {
            global_value = false;
        } else if arg == "-C"
            && !matches!(
                command.as_deref(),
                Some(
                    "diff"
                        | "diff-tree"
                        | "diff-index"
                        | "show"
                        | "log"
                        | "grep"
                        | "blame"
                        | "annotate"
                        | "branch"
                        | "switch"
                        | "commit"
                )
            )
            || command.is_none() && arg == "-c"
            || command.as_deref() == Some("grep")
                && !grep_positional
                && (matches!(
                    arg.to_str(),
                    Some(
                        "--regexp"
                            | "--after-context"
                            | "--before-context"
                            | "--context"
                            | "--binary-files"
                            | "--threads"
                    )
                ) || arg
                    .to_str()
                    .and_then(|s| s.strip_prefix('-'))
                    .and_then(|s| s.strip_suffix(['e', 'A', 'B']))
                    .is_some_and(|flags| {
                        flags.bytes().all(|b| b"hHPaIGnilLcFEvwopWqz".contains(&b))
                    }))
        {
            global_value = true;
        } else if arg == "--" {
            // Clap consumes a leading separator before a trailing vararg starts.
            // rev-parse must see it even when it is the first operand.
            if command.as_deref() == Some("rev-parse")
                && subcommand_index(&args) == Some(position - 1)
            {
                args.push("--".into());
            }
            if command.as_deref() == Some("checkout") || command.as_deref() == Some("grep") {
                args.push("--explicit-separator".into());
            }
            flags = false;
        } else if command.as_deref() == Some("grep") && grep_positional {
            let bytes = arg.as_encoded_bytes();
            if bytes.starts_with(b"-") && bytes.len() > 1 {
                args.push("--post-pattern-flag".into());
                args.push(arg);
                continue;
            }
        } else if command.as_deref() == Some("grep")
            && arg.to_str().is_none()
            && !arg.as_encoded_bytes().starts_with(b"-")
        {
            grep_positional = true;
        } else if let Some(text) = arg.to_str() {
            // A -C after commit reuses a commit, before it changes directory.
            if command.as_deref() == Some("commit")
                && let Some(value) = text.strip_prefix("-C")
            {
                args.push(if value.is_empty() {
                    "--reuse-message".into()
                } else {
                    format!("--reuse-message={value}").into()
                });
                continue;
            }
            if command.as_deref() == Some("switch")
                && let Some(value) = text.strip_prefix("-C")
            {
                arg = if value.is_empty() {
                    "--force-create".into()
                } else {
                    format!("--force-create={value}").into()
                };
                args.push(arg);
                continue;
            }
            // Keep the two spellings in one ordered list. The shorthand
            // changes the mode without resetting the threshold or recursion.
            if matches!(command.as_deref(), Some("diff" | "show"))
                && (text == "--dirstat-by-file" || text.starts_with("--dirstat-by-file="))
            {
                let params = text.strip_prefix("--dirstat-by-file=").unwrap_or_default();
                args.push(format!("--dirstat=files,{params}").into());
                continue;
            }
            // `branch -C` force-copies; clap reserves -C for the directory.
            if command.as_deref() == Some("branch") && text == "-C" {
                args.push("--force-copy".into());
                continue;
            }
            if matches!(
                command.as_deref(),
                Some("diff" | "diff-tree" | "diff-index" | "show" | "log")
            ) && let Some((long, suffix)) = [("-B", "--break-rewrites"), ("-C", "--find-copies")]
                .into_iter()
                .find_map(|(short, long)| text.strip_prefix(short).map(|suffix| (long, suffix)))
            {
                args.push(if suffix.is_empty() {
                    long.into()
                } else if text == "-CC" {
                    "--find-copies-harder".into()
                } else {
                    format!("{long}={}", suffix.strip_prefix('=').unwrap_or(suffix)).into()
                });
                continue;
            }
            if matches!(
                command.as_deref(),
                Some("log" | "show" | "rev-list" | "diff" | "reflog")
            ) {
                // A signed option value is not a new shorthand limit.
                if matches!(text, "-n" | "--max-count" | "--skip")
                    || command.as_deref() == Some("reflog")
                        && matches!(
                            text,
                            "--format"
                                | "--pretty"
                                | "--date"
                                | "--expire"
                                | "--expire-unreachable"
                        )
                {
                    global_value = true;
                } else if matches!(command.as_deref(), Some("log" | "show" | "reflog"))
                    && text == "--oneline"
                {
                    args.push("--oneline".into());
                    args.push("--format=oneline".into());
                    continue;
                } else if let Some(n) = text.strip_prefix('-')
                    && !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit())
                {
                    args.push(format!("--max-count={n}").into());
                    continue;
                }
            }
            match command {
                None if !text.starts_with('-') => command = Some(text.to_owned()),
                // Optional tag line counts must be attached. Leave the next
                // argument available as a pattern, even when it is numeric.
                Some(ref name)
                    if name == "tag"
                        && text
                            .strip_prefix('-')
                            .and_then(|flags| flags.strip_suffix('n'))
                            .is_some_and(|flags| {
                                flags.bytes().all(|b| matches!(b, b'i' | b'l'))
                            }) =>
                {
                    arg.push("1");
                }
                // Git executes refresh when the option is encountered. Later
                // modifiers do not retroactively suppress its diagnostics.
                Some(ref name) if name == "update-index" => match text {
                    "--refresh" | "--really-refresh" => refreshed = true,
                    "--ignore-missing" | "--ignore-submodules" | "--unmerged" if refreshed => {
                        continue;
                    }
                    _ => {}
                },
                Some(ref name) if name == "ls-remote" && text == "-h" => {
                    // As the sole argument -h requests help, otherwise it means --heads.
                    if args.last().is_some_and(|last| last == "ls-remote") {
                        ls_remote_short_help = Some(args.len());
                    }
                    arg = "--branches".into();
                }
                Some(ref name) if name == "grep" => {
                    // Parentheses are operators only before -- and outside
                    // a pattern value. Give clap a flag to record their order.
                    if matches!(text, "(" | ")") {
                        args.push(
                            if text == "(" {
                                "--open-group"
                            } else {
                                "--close-group"
                            }
                            .into(),
                        );
                        continue;
                    }
                    // Clap inherits the global -C directory option. Git uses
                    // the same spelling for context after the grep command.
                    if let Some((flags, count)) = text
                        .strip_prefix('-')
                        .and_then(|short| short.split_once('C'))
                        && flags
                            .bytes()
                            .all(|flag| b"nliLcvFEwGoPaIhHpWqz".contains(&flag))
                    {
                        if !flags.is_empty() {
                            args.push(format!("-{flags}").into());
                        }
                        if count.is_empty() {
                            global_value = true;
                            arg = "--context".into();
                        } else {
                            arg = format!("--context={}", count.strip_prefix('=').unwrap_or(count))
                                .into();
                        }
                    } else if !text.starts_with('-') || text == "-" {
                        grep_positional = true;
                    }
                }
                Some(ref name)
                    if matches!(
                        name.as_str(),
                        "diff" | "diff-tree" | "diff-index" | "status"
                    ) =>
                {
                    if name == "diff"
                        && let Some(value) = text
                            .strip_prefix("-U")
                            .filter(|value| !value.is_empty() && !value.starts_with('='))
                    {
                        arg = format!("--unified={value}").into();
                    } else if let Some(value) = text
                        .strip_prefix("-M")
                        .filter(|value| !value.is_empty() && !value.starts_with('='))
                    {
                        arg = format!("--find-renames={value}").into();
                    }
                }
                Some(ref name) if matches!(name.as_str(), "blame" | "annotate") => {
                    // Git attaches the optional -M/-C scores; -C is otherwise
                    // the global directory option.
                    if let Some(rest) = text.strip_prefix('-')
                        && let Some(letter @ ('M' | 'C')) = rest.chars().next()
                    {
                        let repeats = rest.chars().take_while(|&c| c == letter).count();
                        let score = &rest[repeats..];
                        if score.bytes().all(|byte| byte.is_ascii_digit())
                            && (letter == 'C' || repeats == 1)
                        {
                            let long = if letter == 'M' { "--moves" } else { "--copies" };
                            for _ in 1..repeats {
                                args.push(long.into());
                            }
                            arg = if score.is_empty() {
                                long.into()
                            } else {
                                format!("{long}={score}").into()
                            };
                        }
                    }
                }
                Some(ref name) if name == "reflog" && text == "--end-of-options" => {
                    flags = false;
                    arg = "--".into();
                }
                Some(ref name) if name == "show-ref" => {
                    if let Some(length) = text.strip_prefix("--hash=") {
                        args.push("--hash".into());
                        arg = format!("--abbrev={length}").into();
                    } else if let Some((flags, length)) = text
                        .strip_prefix('-')
                        .and_then(|flags| flags.split_once('s'))
                        && flags.bytes().all(|flag| matches!(flag, b'd' | b'q'))
                    {
                        let length = length.strip_prefix('=').unwrap_or(length);
                        if !length.is_empty() && length.bytes().all(|byte| byte.is_ascii_digit()) {
                            args.push(format!("-{flags}s").into());
                            arg = format!("--abbrev={length}").into();
                        }
                    }
                }
                _ => {}
            }
        }
        args.push(arg);
    }
    if let Some(index) = ls_remote_short_help
        && args.len() == index + 1
    {
        args[index] = "-h".into();
    }
    args
}

fn subcommand_index(args: &[OsString]) -> Option<usize> {
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-C" || arg == "-c" {
            index += 2;
            continue;
        }
        if arg.to_str().is_some_and(|text| text.starts_with('-')) {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

/// Git's `format-patch -<n>` limits the series to `n` commits. rgit's
/// earlier `-n <n>` count spelling is kept; a bare `-n` means `--numbered`.
fn normalize_format_patch(args: Vec<OsString>) -> Vec<OsString> {
    let Some(start) = subcommand_index(&args).filter(|&i| args[i] == "format-patch") else {
        return args;
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let mut output = args[..=start].to_vec();
    let mut rest = args[start + 1..].iter().peekable();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            output.push(arg.clone());
            output.extend(rest.cloned());
            break;
        }
        match arg.to_str() {
            Some(text) if text.strip_prefix('-').is_some_and(digits) => {
                output.push(format!("--max-count={}", &text[1..]).into());
            }
            Some(text) if text.strip_prefix("-n").is_some_and(digits) => {
                output.push(format!("--max-count={}", &text[2..]).into());
            }
            Some("-n")
                if rest
                    .peek()
                    .and_then(|next| next.to_str())
                    .is_some_and(digits) =>
            {
                if let Some(count) = rest.next().and_then(|next| next.to_str()) {
                    output.push(format!("--max-count={count}").into());
                }
            }
            _ => output.push(arg.clone()),
        }
    }
    output
}

static STARTUP_UMASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Called only from main, while the executable is still single-threaded.
#[cfg(unix)]
pub fn initialize_umask() {
    STARTUP_UMASK.get_or_init(rgit_core::environment::capture_startup_umask);
}

static REAL_BINARY_PROCESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn apply_memory_backstop_for_repo(repo: &Repository, bounded_pure_read: bool) -> Result<()> {
    if !REAL_BINARY_PROCESS.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let policy = rgit_core::BombGuardPolicy::for_repo(repo)?;
    // Validate and honor any explicit `rgit.bombGuardMemoryLimit` config; skip
    // Linux cgroup/meminfo probing only on proven bounded pure-read fast paths
    // that never expand trees or inflate blobs (never unbounded `rev-list`).
    if policy.memory_limit.is_some() || !bounded_pure_read {
        let _ = rgit_core::apply_process_memory_backstop(policy.memory_limit)?;
    }
    Ok(())
}

fn install_process_memory_backstop_if_binary(
    directory: &Path,
    overrides: &[OsString],
    pre_repo: &[rgit_core::store::config::Entry],
    env_command: &[rgit_core::store::config::Entry],
) -> Result<()> {
    if !REAL_BINARY_PROCESS.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let mut policy = rgit_core::BombGuardPolicy::default();
    policy.apply_entries(pre_repo)?;
    if let Ok(repo) = Repository::discover_history(directory) {
        policy = rgit_core::BombGuardPolicy::for_repo(&repo)?;
    } else {
        policy.apply_entries(env_command)?;
        for pair in overrides {
            if let Some(limit) =
                rgit_core::bomb_guard::parse_memory_limit_override(pair.as_encoded_bytes())?
            {
                policy.memory_limit = Some(limit);
            }
        }
    }
    let _ = rgit_core::apply_process_memory_backstop(policy.memory_limit)?;
    Ok(())
}

/// Run the executable with native process arguments and streams.
pub fn run_cli() -> ExitCode {
    REAL_BINARY_PROCESS.store(true, std::sync::atomic::Ordering::Relaxed);
    ExitCode::from(execute(
        Path::new("."),
        std::env::args_os(),
        &mut io::stdout().lock(),
    ))
}

fn execute(cwd: &Path, args: impl IntoIterator<Item = OsString>, out: &mut impl Write) -> u8 {
    const { assert!(std::mem::size_of::<Command>() <= COMMAND_SIZE_BUDGET) }
    const { assert!(std::mem::size_of::<Cli>() <= CLI_SIZE_BUDGET) }
    let result = dispatch(cwd, args, out);
    if rgit_core::environment::var_os("RGIT_TRANSPORT_TELEMETRY").is_some() {
        diagnostic!(
            "rgit-transport tls_inits={}",
            transport::tls_initializations()
        );
    }
    match result {
        Ok(code) => code,
        Err(error) => {
            // Match Unix pipelines without turning an ordinary early reader exit
            // into a Rust panic. Other write failures remain visible.
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            {
                return 0;
            }
            if let Some(report) = error.downcast_ref::<PathspecReport>() {
                diagnostic!("{}", report.message);
                return report.code;
            }
            if let Some(transport::Error::Rejected(reason)) =
                error.downcast_ref::<transport::Error>()
            {
                diagnostic!("error: {reason}");
                return 1;
            }
            if let Some(rgit_core::Error::MissingPath { path, revision }) =
                error.downcast_ref::<rgit_core::Error>()
            {
                if !crate::QUIET_CHECKOUT.get() {
                    let mut err = crate::runner::Stderr;
                    let _ = err.write_all(b"fatal: no such path '");
                    let _ = err.write_all(path);
                    let _ = err.write_all(b"' in ");
                    let _ = err.write_all(revision);
                    let _ = err.write_all(b"\n");
                }
                return 128;
            }
            if let Some(rgit_core::Error::MissingWorktreePath(path)) =
                error.downcast_ref::<rgit_core::Error>()
            {
                if !crate::QUIET_CHECKOUT.get() {
                    let mut err = crate::runner::Stderr;
                    let _ = err.write_all(b"fatal: Cannot lstat '");
                    let _ = err.write_all(path);
                    let _ = err.write_all(b"': No such file or directory\n");
                }
                return 128;
            }
            diagnostic!("fatal: {error}");
            128
        }
    }
}

/// A preformatted report printed as-is (C Git `error:` lines) with its own
/// exit status.
#[derive(Debug)]
pub(crate) struct PathspecReport {
    pub(crate) message: String,
    pub(crate) code: u8,
}

impl std::fmt::Display for PathspecReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PathspecReport {}

/// Report a glob or magic pathspec that matched nothing with the user's
/// spelling: `rm` is fatal, path checkout and restore print `error:` and
/// exit 1, as in C Git.
pub(crate) fn pathspec_no_match(
    error: rgit_core::Error,
    canonical: &[Vec<u8>],
    raw: &[OsString],
    fatal: bool,
) -> Box<dyn std::error::Error> {
    if let rgit_core::Error::Other(inner) = &error
        && let Some(rgit_core::write::PathspecNoMatch(item)) = inner.downcast_ref()
    {
        let shown = canonical
            .iter()
            .position(|spec| spec == item)
            .and_then(|at| raw.get(at))
            .map_or_else(
                || BStr::new(item).to_string(),
                |raw| raw.to_string_lossy().into_owned(),
            );
        if fatal {
            return format!("pathspec '{shown}' did not match any files").into();
        }
        return PathspecReport {
            message: format!("error: pathspec '{shown}' did not match any file(s) known to git"),
            code: 1,
        }
        .into();
    }
    error.into()
}

fn dispatch(
    cwd: &Path,
    args: impl IntoIterator<Item = OsString>,
    out: &mut impl Write,
) -> Result<u8> {
    let raw_args: Vec<OsString> = args.into_iter().collect();
    if raw_args.len() == 2 {
        match raw_args[1].to_str() {
            Some("-v" | "--version") => {
                writeln!(out, "rgit version {}", env!("CARGO_PKG_VERSION"))?;
                out.flush()?;
                return Ok(0);
            }
            Some("-V") => {
                writeln!(out, "rgit {}", env!("CARGO_PKG_VERSION"))?;
                out.flush()?;
                return Ok(0);
            }
            _ => {}
        }
    }
    let (mut selection, mut argv) = global::prepare(cwd, raw_args)?;
    if let Some(index) = subcommand_index(&argv) {
        let name = argv[index].to_str().unwrap_or_default();
        selection.query_layout = matches!(name, "rev-parse" | "repo");
        if name == "config" {
            config_cli::normalize(&mut argv, index);
        } else if name == "scalar" {
            scalar_cli::normalize(&mut argv, index, &mut selection.start)?;
        } else if matches!(name, "init" | "init-db")
            && (selection.git_dir.is_some() || selection.work_tree.is_some())
        {
            return Err("init with an explicit Git directory or work tree is unsupported".into());
        }
    }
    let start = selection.start.clone();
    // Trace setup is best effort. Reuse only a successful, repository-free
    // load for admission with identical inputs, never across alias expansion.
    let settings = rgit_core::store::config_stack::load(&start, None, None, true, &[]).ok();
    let trace = diagnostics::Trace::start(&argv, settings.as_deref().unwrap_or_default());
    let result = selection.run(|| {
        dispatch_args(
            normalize_format_patch(normalize_args(argv)),
            &start,
            cwd,
            settings,
            out,
        )
    });
    trace.finish(&result);
    result
}

/// Zero-Clap direct parser for the hottest everyday read/worktree/checkout
/// invocations. Avoids instantiating `clap::Command` (and faulting in Clap
/// builder `.text` pages) on clean invocations while falling back to Clap for
/// any unrecognized option, help text, or error diagnostic.
enum FastParsed {
    Cli(Cli, bool, &'static str, bool),
    Diff(CliOptions, Box<diff_cli::FastDiffArgs>, bool),
}

#[inline(never)]
fn fast_parse_cli(argv: &[OsString]) -> Option<FastParsed> {
    let mut options = CliOptions {
        directory: PathBuf::from(".").into_boxed_path(),
        config_overrides: Vec::new(),
        paginate: false,
        no_pager: false,
        no_advice: false,
        no_replace_objects: false,
        glob_pathspecs: false,
        noglob_pathspecs: false,
        literal_pathspecs: false,
        icase_pathspecs: false,
    };
    let mut i = 1usize;
    while i < argv.len() {
        let s = argv[i].to_str()?;
        if !s.starts_with('-') || s == "-" {
            break;
        }
        match s {
            "-C" => {
                let dir = argv.get(i + 1)?;
                options.directory = PathBuf::from(dir).into_boxed_path();
                i += 2;
            }
            "-c" => {
                let val = argv.get(i + 1)?;
                options.config_overrides.push(val.clone());
                i += 2;
            }
            "-p" | "--paginate" => {
                options.paginate = true;
                options.no_pager = false;
                i += 1;
            }
            "-P" | "--no-pager" => {
                options.no_pager = true;
                options.paginate = false;
                i += 1;
            }
            "--no-advice" => {
                options.no_advice = true;
                i += 1;
            }
            "--no-replace-objects" => {
                options.no_replace_objects = true;
                i += 1;
            }
            _ => return None,
        }
    }
    let name = argv.get(i)?.to_str()?;
    let rest = &argv[i + 1..];
    match name {
        "ls-files" => {
            let args = ergonomics_cli::LsFilesArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Listing(ergonomics_cli::ListingCommand::LsFiles(Box::new(
                        args,
                    ))),
                },
                false,
                "ls-files",
                false,
            ))
        }
        "status" => {
            let args = status_cli::StatusArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Core(CoreCommand::Status(Box::new(args))),
                },
                false,
                "status",
                false,
            ))
        }
        "diff" => {
            let (args, sep) = diff_cli::FastDiffArgs::fast_parse(rest)?;
            Some(FastParsed::Diff(options, Box::new(args), sep))
        }
        "add" => {
            let args = ergonomics_cli::AddArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Workflow(WorkflowCommand::Add(Box::new(args))),
                },
                false,
                "add",
                false,
            ))
        }
        "stage" => {
            let args = ergonomics_cli::AddArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Workflow(WorkflowCommand::Stage(Box::new(args))),
                },
                false,
                "stage",
                false,
            ))
        }
        "checkout" => {
            let (quiet, args) = ergonomics_cli::CheckoutArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Workflow(WorkflowCommand::Checkout(Box::new(QuietArgs {
                        quiet,
                        args,
                    }))),
                },
                false,
                "checkout",
                false,
            ))
        }
        "rev-parse" => {
            let args = query_cli::OrderedArgs::fast_parse_rev_parse(rest)?;
            let sep = argv.iter().any(|arg| arg == "--");
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::MetadataQuery(query_cli::MetadataQuery::RevParse(Box::new(
                        args,
                    ))),
                },
                sep,
                "rev-parse",
                false,
            ))
        }
        "count-objects" => {
            let args = pack_plumbing_cli::CountObjects::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::PackPlumbing(pack_plumbing_cli::PackPlumbing::CountObjects(
                        Box::new(args),
                    )),
                },
                false,
                "count-objects",
                false,
            ))
        }
        "cat-file" => {
            let args = plumbing_cli::CatFile::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Object(plumbing_cli::ObjectCommand::CatFile(Box::new(args))),
                },
                false,
                "cat-file",
                false,
            ))
        }
        "merge-base" => {
            let args = MergeBaseArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Core(CoreCommand::MergeBase(Box::new(args))),
                },
                false,
                "merge-base",
                false,
            ))
        }
        "rev-list" => {
            let (args, sep) = history_cli::RevList::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Core(CoreCommand::RevList(Box::new(args))),
                },
                sep,
                "rev-list",
                false,
            ))
        }
        "tag" => {
            let args = daily::Tag::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Daily(daily::DailyCommand::Tag(Box::new(args))),
                },
                false,
                "tag",
                false,
            ))
        }
        "branch" => {
            let (quiet, args, show_current) = ergonomics_cli::BranchArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Core(CoreCommand::Branch(Box::new(QuietArgs {
                        quiet,
                        args,
                    }))),
                },
                false,
                "branch",
                show_current,
            ))
        }
        "for-each-ref" => {
            let args = plumbing_cli::ForEachRef::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Object(plumbing_cli::ObjectCommand::ForEachRef(Box::new(
                        args,
                    ))),
                },
                false,
                "for-each-ref",
                false,
            ))
        }
        "merge-tree" => {
            let args = tree_plumbing_cli::MergeTreeArgs::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::TreePlumbing(
                        tree_plumbing_cli::TreePlumbingCommand::MergeTree(Box::new(args)),
                    ),
                },
                false,
                "merge-tree",
                false,
            ))
        }
        "log" => {
            let (args, sep) = daily::Log::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::History(history_cli::HistoryCommand::Log(Box::new(args))),
                },
                sep,
                "log",
                false,
            ))
        }
        "show" => {
            let (args, sep) = daily::Show::fast_parse(rest)?;
            Some(FastParsed::Cli(
                Cli {
                    options,
                    command: Command::Daily(daily::DailyCommand::Show(Box::new(args))),
                },
                sep,
                "show",
                false,
            ))
        }
        _ => None,
    }
}

// Build only the selected command for ordinary read queries. Use the
// same derived argument definitions and extraction as the full parser.
// Help, diagnostics and all other invocations need the complete command.
#[cold]
#[inline(never)]
fn query_matches(argv: &[OsString]) -> Option<clap::ArgMatches> {
    let name = argv.get(subcommand_index(argv)?)?.to_str()?;
    let command = match name {
        "log" => daily::Log::augment_args(ClapCommand::new("log")),
        "diff" => diff_cli::DiffArgs::augment_args(ClapCommand::new("diff")),
        "rev-list" => history_cli::RevList::augment_args(ClapCommand::new("rev-list")),
        "grep" => plumbing_cli::Grep::augment_args(ClapCommand::new("grep")),
        "blame" => blame_cli::BlameArgs::augment_args(ClapCommand::new("blame")),
        _ => return None,
    };
    CliOptions::augment_args(ClapCommand::new("rgit"))
        .subcommand(command)
        .try_get_matches_from(argv)
        .ok()
}

enum ClapFallback {
    Parsed(Cli, bool, String, bool),
    Exit(u8),
}

#[cold]
#[inline(never)]
fn parse_clap_fallback(argv: &[OsString], out: &mut impl Write) -> Result<ClapFallback> {
    let mut matches =
        match query_matches(argv).map_or_else(|| Cli::command().try_get_matches_from(argv), Ok) {
            Ok(matches) => matches,
            Err(error)
                if error.use_stderr()
                    && subcommand_index(argv).is_none_or(|i| {
                        global::unknown_option(&argv[..i])
                            || (error.kind() == clap::error::ErrorKind::UnknownArgument
                                && matches!(argv[i].to_str(), Some("diff" | "stash" | "restore")))
                            || matches!(
                                argv[i].to_str(),
                                Some(
                                    "tag"
                                        | "apply"
                                        | "ls-files"
                                        | "ls-tree"
                                        | "describe"
                                        | "update-index"
                                        | "cat-file"
                                        | "grep"
                                        | "mktag"
                                        | "show-ref"
                                        | "refs"
                                        | "reflog"
                                        | "notes"
                                        | "for-each-ref"
                                        | "version"
                                        | "var"
                                        | "help"
                                        | "scalar"
                                        | "url-parse"
                                        | "repo"
                                        | "bugreport"
                                        | "diagnose"
                                        | "for-each-repo"
                                        | "column"
                                        | "config"
                                        | "stripspace"
                                )
                            )
                    }) =>
            {
                runner::print_error(&error, out)?;
                return Ok(ClapFallback::Exit(129));
            }
            Err(error) => {
                // Revision commands diagnose unknown switches as fatal.
                let fatal = error.kind() == clap::error::ErrorKind::UnknownArgument
                    && subcommand_index(argv)
                        .is_some_and(|i| matches!(argv[i].to_str(), Some("show" | "log")));
                runner::print_error(&error, out)?;
                return Ok(ClapFallback::Exit(if fatal {
                    128
                } else {
                    error.exit_code() as u8
                }));
            }
        };
    let separator = argv.iter().any(|arg| arg == "--");
    if let Some((name, args)) = matches.subcommand()
        && let Some(code) = query_cli::check_revision_operands(name, args, separator)?
    {
        return Ok(ClapFallback::Exit(code));
    }
    let subcommand = matches.subcommand_name().unwrap_or_default().to_owned();
    // --show-current, like a branch listing, is requested output.
    let show_current = matches
        .subcommand()
        .is_some_and(|(name, args)| name == "branch" && args.get_flag("show_current"));
    let mut show_order = None;
    if let Some(("show", args)) = matches.subcommand() {
        // -s clears previous output flags. A subsequent name selector
        // conflicts with -s instead of re-enabling the diff.
        let order = daily::ShowOrder::from_matches(args);
        if order.no_patch
            && ["name_only", "name_status"]
                .iter()
                .any(|name| args.get_flag(name) && args.index_of(name) > args.index_of("no_patch"))
        {
            diagnostic!(
                "fatal: options '--name-only', '--name-status', '--check', and '-s' cannot be used together"
            );
            return Ok(ClapFallback::Exit(128));
        }
        show_order = Some(order);
    }
    let inputs = matches
        .subcommand()
        .and_then(|(name, args)| (name == "rev-list").then_some(args))
        .map(query_cli::ordered_inputs)
        .transpose()?;
    let grep_terms = matches
        .subcommand()
        .and_then(|(name, args)| (name == "grep").then_some(args))
        .map(plumbing_cli::grep_cli::ordered_terms);
    let mut cli = match Cli::from_arg_matches_mut(&mut matches) {
        Ok(cli) => cli,
        Err(error) => {
            runner::print_error(&error, out)?;
            return Ok(ClapFallback::Exit(error.exit_code() as u8));
        }
    };
    if let (Command::Daily(daily::DailyCommand::Show(args)), Some(order)) =
        (&mut cli.command, show_order)
    {
        args.apply_order(order);
    }
    if let (Command::Object(plumbing_cli::ObjectCommand::Grep(args)), Some(terms)) =
        (&mut cli.command, grep_terms)
    {
        args.terms = terms;
    }
    if let (Command::Core(CoreCommand::RevList(args)), Some(inputs)) = (&mut cli.command, inputs) {
        args.inputs = inputs;
    }
    Ok(ClapFallback::Parsed(
        cli,
        separator,
        subcommand,
        show_current,
    ))
}

fn dispatch_args(
    mut argv: Vec<OsString>,
    start: &Path,
    cwd: &Path,
    mut settings: Option<Vec<rgit_core::store::config_stack::Setting>>,
    out: &mut impl Write,
) -> Result<u8> {
    let mut visited = std::collections::HashSet::new();
    loop {
        let (mut cli, separator, subcommand, show_current) =
            if let Some(parsed) = fast_parse_cli(&argv) {
                match parsed {
                    FastParsed::Cli(cli, sep, name, show_current) => {
                        (cli, sep, name.to_owned(), show_current)
                    }
                    FastParsed::Diff(mut options, mut diff_args, sep) => {
                        if options.directory.as_ref() == Path::new(".") {
                            options.directory = start.into();
                        } else if options.directory.as_ref() != start {
                            options.directory = dunce::canonicalize(cwd.join(&options.directory))?
                                .into_boxed_path();
                        }
                        let initial_bomb_guard = if let Some(initial) = settings.as_deref()
                            && options.directory.as_ref() == start
                        {
                            Some(extract_external_bomb_guard(initial))
                        } else {
                            None
                        };
                        if let Some(initial) = settings.take()
                            && options.config_overrides.is_empty()
                            && options.directory.as_ref() == start
                        {
                            external_git::admit_with_settings(start, &initial)?;
                        } else {
                            external_git::admit_repository(
                                &options.directory,
                                &options.config_overrides,
                            )?;
                        }
                        diff_args.path_separator = sep;
                        return run_fast_diff(options, diff_args, out, initial_bomb_guard);
                    }
                }
            } else {
                match parse_clap_fallback(&argv, out)? {
                    ClapFallback::Parsed(cli, separator, subcommand, show_current) => {
                        (cli, separator, subcommand, show_current)
                    }
                    ClapFallback::Exit(code) => return Ok(code),
                }
            };
        // prepare already resolved the invocation directory and every leading -C.
        // A subcommand can also supply clap's global -C.
        if cli.options.directory.as_ref() == Path::new(".") {
            cli.options.directory = start.into();
        } else if cli.options.directory.as_ref() != start {
            cli.options.directory =
                dunce::canonicalize(cwd.join(&cli.options.directory))?.into_boxed_path();
        }
        if let Command::Daily(daily::DailyCommand::Config(args)) = &cli.command
            && args.standalone()
        {
            // Do not discover a repository for a standalone config command,
            // even indirectly through the pager's configuration lookup.
            return rgit_core::with_permissive_fsync_config(|| {
                run(cli, out, &mut runner::Stderr, None)
            });
        }
        let (initial_fsync, initial_bomb_guard) = if let Some(initial) = settings.as_deref()
            && cli.options.directory.as_ref() == start
        {
            (
                Some(extract_external_fsync(initial)),
                Some(extract_external_bomb_guard(initial)),
            )
        } else {
            (None, None)
        };
        if !matches!(
            subcommand.as_str(),
            "init"
                | "init-db"
                | "clone"
                | "version"
                | "show-index"
                | "get-tar-commit-id"
                | "help"
                | "scalar"
                | "url-parse"
                | "http-backend"
        ) {
            if let Some(initial) = settings.as_deref()
                && cli.options.config_overrides.is_empty()
                && cli.options.directory.as_ref() == start
            {
                external_git::admit_with_settings(start, initial)?;
            } else {
                external_git::admit_repository(
                    &cli.options.directory,
                    &cli.options.config_overrides,
                )?;
            }
        }
        match &mut cli.command {
            Command::Core(CoreCommand::Branch(args)) if show_current => args.quiet = false,
            Command::Core(CoreCommand::Diff(args)) => args.path_separator = separator,
            Command::Daily(daily::DailyCommand::Show(args)) => args.path_separator = separator,
            Command::Core(CoreCommand::RevList(args)) => args.path_separator = separator,
            Command::History(history_cli::HistoryCommand::Log(args)) => {
                args.path_separator = separator
            }
            Command::ObjectTools(tools) => {
                if let Some(args) = tools.last_modified_mut() {
                    args.path_separator = separator;
                }
            }
            _ => {}
        }
        let external_for_fast = settings.take();
        if let Some(code) = try_run_fast_read(
            &cli,
            &argv,
            &subcommand,
            start,
            external_for_fast.as_deref(),
            initial_bomb_guard.as_ref(),
            out,
        )? {
            return Ok(code);
        }
        let Command::External(args) = &cli.command else {
            return run_with_pager(cli, &subcommand, out, initial_fsync, initial_bomb_guard);
        };
        let (name, rest) = args.split_first().ok_or("missing external command")?;
        let key = os_bytes(name)?;
        if [
            b"remote-http".as_slice(),
            b"remote-https",
            b"http-push",
            b"http-fetch",
        ]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name))
        {
            return Err("external HTTP transport commands are unsupported".into());
        }
        if key.eq_ignore_ascii_case(b"shell") {
            return Err("git shell is unsupported; use a native Git service directly".into());
        }
        if key
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"remote-"))
        {
            return Err("external remote helpers are unsupported".into());
        }
        if key.eq_ignore_ascii_case(b"filter-branch") {
            return Err("filter-branch is unsupported: shell filters are disabled".into());
        }
        if !external_git::valid_name(key) {
            return Err("invalid external Git command name".into());
        }
        let directory = cli.options.directory.to_path_buf();
        let repo = external_git::discover(&directory)?;
        let settings =
            external_git::settings(&directory, repo.as_ref(), &cli.options.config_overrides)?;
        let alias = settings.iter().rev().find(|setting| {
            global::alias_name(setting).is_some_and(|value| {
                if setting.entry.subsection.is_some() {
                    value == key
                } else {
                    value.eq_ignore_ascii_case(key)
                }
            })
        });
        let Some(alias) = alias else {
            if let Some(code) = external_git::plugin(
                &directory,
                repo.as_ref(),
                name,
                rest,
                &cli.options.config_overrides,
            )? {
                return Ok(code);
            }
            // These commands require an alias or extension. Preserve their
            // documented refusal instead of treating them as typos.
            if let Some(command @ ("hook" | "completion" | "prompt")) = name.to_str() {
                return Err(format!("unknown Git command '{command}'").into());
            }
            if let Some(correction) = name.to_str().and_then(|s| global::correction(s, &settings))
                && let Some(i) = subcommand_index(&argv)
            {
                argv[i] = correction.into();
                continue;
            }
            diagnostic!(
                "rgit: '{}' is not a git command. See 'rgit --help'.",
                name.to_string_lossy()
            );
            return Ok(1);
        };
        if !alias.protected()
            && let Some(repo) = &repo
        {
            external_git::require_trust(repo, &settings)?;
        }
        if visited.len() == 32 || !visited.insert(key.to_vec()) {
            return Err("Git alias recursion limit or cycle".into());
        }
        let alias = alias
            .entry
            .value
            .as_deref()
            .ok_or("Git alias requires a value")?;
        if let Some(script) = alias.strip_prefix(b"!") {
            return external_git::shell_alias(
                &directory,
                repo.as_ref(),
                script,
                rest,
                &cli.options.config_overrides,
            );
        }
        let words = external_git::alias_words(alias)?;
        if words[0].as_encoded_bytes().starts_with(b"-") {
            return Err("Git alias may not change global options".into());
        }
        argv = vec![
            OsString::from("rgit"),
            "-C".into(),
            directory.into_os_string(),
        ];
        if cli.options.no_pager {
            argv.push("--no-pager".into());
        } else if cli.options.paginate {
            argv.push("--paginate".into());
        }
        if cli.options.no_advice {
            argv.push("--no-advice".into());
        }
        if cli.options.no_replace_objects {
            argv.push("--no-replace-objects".into());
        }
        for (enabled, name) in [
            (cli.options.glob_pathspecs, "--glob-pathspecs"),
            (cli.options.noglob_pathspecs, "--noglob-pathspecs"),
            (cli.options.literal_pathspecs, "--literal-pathspecs"),
            (cli.options.icase_pathspecs, "--icase-pathspecs"),
        ] {
            if enabled {
                argv.push(name.into());
            }
        }
        for value in cli.options.config_overrides.drain(..) {
            argv.extend(["-c".into(), value]);
        }
        let index = argv.len();
        argv.extend(words);
        argv.extend(rest.iter().cloned());
        if argv[index] == "config" {
            config_cli::normalize(&mut argv, index);
        } else if argv[index] == "scalar" {
            let mut alias_start = start.to_path_buf();
            scalar_cli::normalize(&mut argv, index, &mut alias_start)?;
        }
        argv = normalize_args(argv);
    }
}

fn extract_external_bomb_guard(
    settings: &[rgit_core::store::config_stack::Setting],
) -> (
    Vec<rgit_core::store::config::Entry>,
    Vec<rgit_core::store::config::Entry>,
) {
    use rgit_core::store::config_stack::Scope;
    let mut pre_repo = Vec::new();
    let mut env_command = Vec::new();
    for setting in settings {
        if !rgit_core::is_bomb_guard_config_entry(&setting.entry) {
            continue;
        }
        match setting.scope {
            Scope::System | Scope::Global => pre_repo.push(setting.entry.clone()),
            Scope::Command => env_command.push(setting.entry.clone()),
            Scope::Local | Scope::Worktree => {}
        }
    }
    (pre_repo, env_command)
}

fn extract_external_fsync(
    settings: &[rgit_core::store::config_stack::Setting],
) -> (
    Vec<rgit_core::store::config::Entry>,
    Vec<rgit_core::store::config::Entry>,
    bool,
) {
    use rgit_core::store::config_stack::Scope;
    let mut pre_repo = Vec::new();
    let mut env_command = Vec::new();
    let mut has_conditional_include = false;
    for setting in settings {
        if setting.entry.section.eq_ignore_ascii_case(b"includeif")
            && matches!(
                setting.scope,
                Scope::System | Scope::Global | Scope::Command
            )
        {
            has_conditional_include = true;
            continue;
        }
        if !rgit_core::FsyncPolicy::is_fsync_key(&setting.entry) {
            continue;
        }
        match setting.scope {
            Scope::System | Scope::Global => pre_repo.push(setting.entry.clone()),
            Scope::Command => env_command.push(setting.entry.clone()),
            Scope::Local | Scope::Worktree => {}
        }
    }
    (pre_repo, env_command, has_conditional_include)
}

/// Parse plain read-only `branch` listing flags directly from normalized `argv`.
/// Returns `Some((locals, remotes))` only for clean flag-only listings without
/// patterns, format, sort, verbose, filter, or color-always options.
fn fast_branch_list_flags(argv: &[OsString]) -> Option<(bool, bool)> {
    let idx = subcommand_index(argv)?;
    if argv.get(idx)?.to_str()? != "branch" {
        return None;
    }
    let mut all = false;
    let mut remotes = false;
    for arg in &argv[idx + 1..] {
        let s = arg.to_str()?;
        match s {
            "-a" | "--all" => all = true,
            "-r" | "--remotes" => remotes = true,
            "-l" | "--list" | "-q" | "--quiet" | "--no-color" | "--color=never"
            | "--color=auto" => {}
            _ => return None,
        }
    }
    Some((all || !remotes, all || remotes))
}

/// True when `argv` is a plain default `for-each-ref` listing (no patterns,
/// sort, count, format, quote, filter, or color-always options).
fn fast_default_for_each_ref(argv: &[OsString]) -> bool {
    let Some(idx) = subcommand_index(argv) else {
        return false;
    };
    if argv.get(idx).and_then(|s| s.to_str()) != Some("for-each-ref") {
        return false;
    }
    argv[idx + 1..].iter().all(|arg| {
        matches!(
            arg.to_str(),
            Some("--no-color" | "--color=never" | "--color=auto")
        )
    })
}

fn fast_color_is_always_or_invalid(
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

/// Single-repo-open, zero-duplicate-config fast dispatcher for the hottest
/// pure read-only commands (`branch`, `tag`, `for-each-ref`, `rev-list`, `log`)
/// when stdout is non-TTY (or `--no-pager`), there are no `-c` overrides,
/// pathspec flags, or conditional/local config includes, and no promisor remote.
/// Returns `Ok(None)` to fall back cleanly to the full `run_with_pager` path.
fn try_run_fast_read(
    cli: &Cli,
    argv: &[OsString],
    subcommand: &str,
    start: &Path,
    external_settings: Option<&[rgit_core::store::config_stack::Setting]>,
    initial_bomb_guard: Option<&(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
    )>,
    out: &mut impl Write,
) -> Result<Option<u8>> {
    if !matches!(
        subcommand,
        "branch" | "tag" | "for-each-ref" | "rev-list" | "log"
    ) {
        return Ok(None);
    }
    if cli.options.directory.as_ref() != start
        || !cli.options.config_overrides.is_empty()
        || cli.options.no_replace_objects
        || cli.options.glob_pathspecs
        || cli.options.noglob_pathspecs
        || cli.options.literal_pathspecs
        || cli.options.icase_pathspecs
        || (!cli.options.no_pager && terminal::is_terminal())
    {
        return Ok(None);
    }
    let Some(external) = external_settings else {
        return Ok(None);
    };
    if external
        .iter()
        .any(|s| s.entry.section.eq_ignore_ascii_case(b"includeif"))
    {
        return Ok(None);
    }
    // Check cheap command-shape gates before touching the filesystem so
    // non-qualifying invocations (e.g. `branch new`, `tag -a`, `log -p`)
    // never open the repository twice.
    let branch_flags = if subcommand == "branch" {
        match fast_branch_list_flags(argv) {
            Some(flags) => Some(flags),
            None => return Ok(None),
        }
    } else {
        None
    };
    if subcommand == "for-each-ref" && !fast_default_for_each_ref(argv) {
        return Ok(None);
    }
    if let Command::Daily(daily::DailyCommand::Tag(args)) = &cli.command
        && !daily::is_fast_tag_candidate(args)
    {
        return Ok(None);
    }
    if let Command::History(history_cli::HistoryCommand::Log(args)) = &cli.command
        && !daily::is_fast_log_candidate(args)
    {
        return Ok(None);
    }
    if let Command::Core(CoreCommand::RevList(args)) = &cli.command
        && args.inputs.iter().any(|arg| arg == b"--stdin")
    {
        return Ok(None);
    }

    let directory = cli.options.directory.as_ref();
    let repo = Repository::discover_history(directory)?;
    if repo.has_local_config_includes() || repo.has_promisor_remote() {
        return Ok(None);
    }

    let (bg_pre_repo, bg_env_command) = match initial_bomb_guard {
        Some((pre, env)) => (pre.clone(), env.clone()),
        None => extract_external_bomb_guard(external),
    };
    struct Restore(rgit_core::pathspec::Defaults, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATH_FLAGS.set(self.0);
            QUOTE_HIGH.set(self.1);
        }
    }
    let previous = PATH_FLAGS.replace(rgit_core::pathspec::Defaults::default());
    let _restore = Restore(previous, QUOTE_HIGH.replace(true));

    rgit_core::with_external_bomb_guard_config(bg_pre_repo, bg_env_command, || {
        let bounded_pure_read = !matches!(&cli.command, Command::Core(CoreCommand::RevList(_)));
        apply_memory_backstop_for_repo(&repo, bounded_pure_read)?;
        match &cli.command {
            Command::Core(CoreCommand::Branch(_)) => {
                let Some((locals, remotes)) = branch_flags else {
                    return Ok(None);
                };
                if fast_color_is_always_or_invalid(&repo, external, b"branch") {
                    return Ok(None);
                }
                let mut buf = Vec::new();
                if repo.fast_branch_listing(locals, remotes, &mut buf)? {
                    out.write_all(&buf)?;
                    out.flush()?;
                    return Ok(Some(0));
                }
                Ok(None)
            }
            Command::Daily(daily::DailyCommand::Tag(args)) => {
                daily::run_tag_fast(&repo, args, external, out)
            }
            Command::Object(plumbing_cli::ObjectCommand::ForEachRef(_)) => {
                if fast_color_is_always_or_invalid(&repo, external, b"ui") {
                    return Ok(None);
                }
                let format = rgit_core::ref_format::Format::parse(
                    "%(objectname) %(objecttype)\t%(refname)",
                )?;
                let mut warnings = Vec::new();
                let rows = repo.ref_rows_with_warnings(
                    &rgit_core::ref_format::RefQuery {
                        source: rgit_core::ref_format::RefSource::All,
                        patterns: &[],
                        include_root: false,
                        exclude: &[],
                        start_after: None,
                        quote: None,
                        merged: &[],
                        no_merged: &[],
                        contains: &[],
                        no_contains: &[],
                        points_at: &[],
                        ignore_case: false,
                        sort: &[],
                        count: None,
                        format: &format,
                        config_directory: Some(directory),
                        config_overrides: &[],
                    },
                    &mut warnings,
                )?;
                for warning in warnings {
                    use rgit_core::ref_format::RefWarning;
                    let (kind, name) = match warning {
                        RefWarning::NonCommit(id, kind) => {
                            diagnostic!("error: object {id} is a {kind}, not a commit");
                            continue;
                        }
                        RefWarning::BadName(name) => ("ref with broken name", name),
                        RefWarning::Broken(name) => ("broken ref", name),
                    };
                    diagnostic!("warning: ignoring {kind} {}", BStr::new(&name));
                }
                out.write_all(rows.as_lines())?;
                out.flush()?;
                Ok(Some(0))
            }
            Command::Core(CoreCommand::RevList(args)) => {
                let code = query_cli::run_rev_list_with_repo(&repo, directory, &[], out, args)?;
                out.flush()?;
                Ok(Some(code))
            }
            Command::History(history_cli::HistoryCommand::Log(args)) => {
                daily::run_log_fast(&repo, directory, args, external, out)
            }
            _ => Ok(None),
        }
    })
}

fn run_fast_diff(
    options: CliOptions,
    args: Box<diff_cli::FastDiffArgs>,
    out: &mut impl Write,
    initial_bomb_guard: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
    )>,
) -> Result<u8> {
    let directory = options.directory.to_path_buf();
    let (bg_pre_repo, bg_env_command) = match initial_bomb_guard {
        Some(pair) => pair,
        None => {
            let loaded = rgit_core::store::config_stack::load(&directory, None, None, true, &[])?;
            extract_external_bomb_guard(&loaded)
        }
    };
    let run_it = |out: &mut dyn Write| -> Result<u8> {
        let mut out_wrap = out;
        struct Restore(rgit_core::pathspec::Defaults, bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                PATH_FLAGS.set(self.0);
                QUOTE_HIGH.set(self.1);
            }
        }
        let previous = PATH_FLAGS.replace(rgit_core::pathspec::Defaults {
            glob: options.glob_pathspecs,
            noglob: options.noglob_pathspecs,
            literal: options.literal_pathspecs,
            icase: options.icase_pathspecs,
        });
        let _restore = Restore(previous, QUOTE_HIGH.replace(true));
        let overrides = options.config_overrides.clone();
        let dir_for_promisor = directory.clone();
        let overrides_for_promisor = overrides.clone();
        let invoke = || -> Result<u8> {
            rgit_core::with_external_bomb_guard_config(
                bg_pre_repo.clone(),
                bg_env_command.clone(),
                || -> Result<u8> {
                    install_process_memory_backstop_if_binary(
                        &directory,
                        &overrides,
                        &bg_pre_repo,
                        &bg_env_command,
                    )?;
                    transport::with_promisor_options(
                        move || {
                            transport_options(&dir_for_promisor, Some(&overrides_for_promisor))
                                .map_err(|error| std::io::Error::other(error.to_string()).into())
                        },
                        || {
                            let overrides_launcher = overrides.clone();
                            rgit_core::filter::with_launcher(
                                directory.clone(),
                                overrides.clone(),
                                external_git::FilterLauncher {
                                    overrides: overrides_launcher,
                                },
                                || {
                                    rgit_core::fsmonitor::with_hook(
                                        directory.clone(),
                                        overrides.clone(),
                                        external_git::FsmonitorHook,
                                        || {
                                            let code =
                                                args.run(&directory, &overrides, &mut out_wrap)?;
                                            out_wrap.flush()?;
                                            Ok(code)
                                        },
                                    )
                                },
                            )
                        },
                    )
                },
            )
        };
        let invoke_replace = || {
            if options.no_replace_objects {
                rgit_core::without_replace_objects(invoke)
            } else {
                invoke()
            }
        };
        if options.config_overrides.is_empty() {
            invoke_replace()
        } else {
            match rgit_core::with_config_overrides(&options.config_overrides, invoke_replace) {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            }
        }
    };
    if options.no_pager || !terminal::is_terminal() {
        return run_it(out);
    }
    let Some(mut pager) = external_git::pager(
        &directory,
        "diff",
        true,
        options.paginate,
        &options.config_overrides,
    )?
    else {
        return run_it(out);
    };
    let result = if let Some(mut input) = pager.stdin.take() {
        run_it(&mut input)
    } else {
        Err(io::Error::other("pager input unavailable").into())
    };
    let status = pager.wait()?;
    if !status.success() && result.is_ok() {
        return Err(io::Error::other(format!("pager exited with {status}")).into());
    }
    result
}

fn run_with_pager(
    cli: Cli,
    name: &str,
    out: &mut impl Write,
    initial_fsync: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
        bool,
    )>,
    initial_bomb_guard: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
    )>,
) -> Result<u8> {
    use daily::DailyCommand;
    use history_cli::HistoryCommand;

    let default = match &cli.command {
        Command::History(HistoryCommand::Log(_))
        | Command::Daily(DailyCommand::Show(_))
        | Command::Core(CoreCommand::Diff(_)) => true,
        Command::Core(CoreCommand::Branch(args)) => args.args.lists_branches(),
        _ => false,
    };
    let mut err = crate::runner::Stderr;
    if cli.options.no_pager || name.is_empty() && !cli.options.paginate || !terminal::is_terminal()
    {
        return run_with_external(cli, out, &mut err, initial_fsync, initial_bomb_guard);
    }
    let directory = cli.options.directory.to_path_buf();
    let Some(mut pager) = external_git::pager(
        &directory,
        name,
        default,
        cli.options.paginate,
        &cli.options.config_overrides,
    )?
    else {
        return run_with_external(cli, out, &mut err, initial_fsync, initial_bomb_guard);
    };
    let result = if let Some(mut input) = pager.stdin.take() {
        run_with_external(cli, &mut input, &mut err, initial_fsync, initial_bomb_guard)
    } else {
        Err(io::Error::other("pager input unavailable").into())
    };
    let status = pager.wait()?;
    if !status.success() && result.is_ok() {
        return Err(io::Error::other(format!("pager exited with {status}")).into());
    }
    result
}

fn run(
    cli: Cli,
    out: &mut dyn Write,
    err: &mut dyn Write,
    initial_fsync: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
        bool,
    )>,
) -> Result<u8> {
    run_with_external(cli, out, err, initial_fsync, None)
}

fn run_with_external(
    cli: Cli,
    mut out: &mut dyn Write,
    mut err: &mut dyn Write,
    initial_fsync: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
        bool,
    )>,
    initial_bomb_guard: Option<(
        Vec<rgit_core::store::config::Entry>,
        Vec<rgit_core::store::config::Entry>,
    )>,
) -> Result<u8> {
    let is_config_cmd = matches!(cli.command, Command::Daily(daily::DailyCommand::Config(_)));
    let loaded_external = if initial_fsync.is_none() || initial_bomb_guard.is_none() {
        match rgit_core::store::config_stack::load(&cli.options.directory, None, None, true, &[]) {
            Ok(loaded) => Some(loaded),
            Err(_) if is_config_cmd => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let (pre_repo, env_command, has_conditional_include) = match initial_fsync {
        Some(triple) => triple,
        None => match loaded_external.as_deref() {
            Some(loaded) => extract_external_fsync(loaded),
            None => (Vec::new(), Vec::new(), false),
        },
    };
    let (bg_pre_repo, bg_env_command) = match initial_bomb_guard {
        Some(pair) => pair,
        None => match loaded_external.as_deref() {
            Some(loaded) => extract_external_bomb_guard(loaded),
            None => (Vec::new(), Vec::new()),
        },
    };
    let base_policy =
        match rgit_core::FsyncPolicy::resolve_entries(pre_repo.iter().chain(env_command.iter())) {
            Ok(policy) => policy,
            Err(_) if is_config_cmd => rgit_core::FsyncPolicy::default(),
            Err(error) => return Err(error.into()),
        };
    let execute = || {
        let dir = cli.options.directory.to_path_buf();
        let overrides = cli.options.config_overrides.clone();
        rgit_core::with_external_bomb_guard_config(
            bg_pre_repo.clone(),
            bg_env_command.clone(),
            || {
                let apply_backstop = || {
                    install_process_memory_backstop_if_binary(
                        &dir,
                        &overrides,
                        &bg_pre_repo,
                        &bg_env_command,
                    )
                };
                if overrides.is_empty() {
                    apply_backstop()?;
                } else {
                    rgit_core::with_config_overrides(&overrides, apply_backstop)??;
                }
                rgit_core::with_external_fsync_config_and_includes(
                    pre_repo,
                    env_command,
                    has_conditional_include,
                    base_policy,
                    || run_inner(cli, &mut out, &mut err),
                )
            },
        )
    };
    if is_config_cmd {
        rgit_core::with_permissive_fsync_config(execute)
    } else {
        execute()
    }
}

fn run_inner(cli: Cli, mut out: &mut dyn Write, mut err: &mut dyn Write) -> Result<u8> {
    struct Restore(rgit_core::pathspec::Defaults, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATH_FLAGS.set(self.0);
            QUOTE_HIGH.set(self.1);
        }
    }
    let previous = PATH_FLAGS.replace(rgit_core::pathspec::Defaults {
        glob: cli.options.glob_pathspecs,
        noglob: cli.options.noglob_pathspecs,
        literal: cli.options.literal_pathspecs,
        icase: cli.options.icase_pathspecs,
    });
    let _restore = Restore(previous, QUOTE_HIGH.replace(true));
    let mut no_replace = cli.options.no_replace_objects;
    if !no_replace
        && !cli.options.config_overrides.is_empty()
        && matches!(
            cli.command,
            Command::Core(CoreCommand::RevList(_))
                | Command::Metadata(_)
                | Command::MetadataQuery(_)
        )
    {
        use rgit_core::store::config_stack::{Scope, load};
        let settings = load(
            &cli.options.directory,
            None,
            Some(Scope::Command),
            false,
            &cli.options.config_overrides,
        )?;
        if let Some(setting) = external_git::setting(&settings, b"core", None, b"usereplacerefs") {
            no_replace = !setting.entry.boolean()?;
        }
    }
    let autoupdate = rerere_autoupdate_setting(&cli)?;
    let (result, notices) = rgit_core::write::with_rerere_session(autoupdate, || {
        let invoke = |cli: Cli, out: &mut dyn Write, err: &mut dyn Write| {
            if no_replace {
                rgit_core::without_replace_objects(|| run_configured(cli, out, err))
            } else {
                run_configured(cli, out, err)
            }
        };
        if cli.options.config_overrides.is_empty() {
            invoke(cli, &mut out, &mut err)
        } else {
            let overrides = cli.options.config_overrides.clone();
            match rgit_core::with_config_overrides(&overrides, || invoke(cli, &mut out, &mut err)) {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            }
        }
    });
    err.write_all(&notices)?;
    err.flush()?;
    result
}

fn run_configured(cli: Cli, mut out: &mut dyn Write, mut err: &mut dyn Write) -> Result<u8> {
    let directory = cli.options.directory.to_path_buf();
    if matches!(
        cli.command,
        Command::Core(CoreCommand::Reset(_))
            | Command::TreePlumbing(_)
            | Command::Daily(daily::DailyCommand::Show(_))
    ) && let Ok(repo) = Repository::discover_history(&directory)
    {
        let settings = repo.config_stack(&directory, None, true, &cli.options.config_overrides)?;
        configure_quoting(&settings)?;
    }
    if matches!(
        cli.command,
        Command::Workflow(
            WorkflowCommand::Add(_)
                | WorkflowCommand::Stage(_)
                | WorkflowCommand::Checkout(_)
                | WorkflowCommand::Commit(_)
                | WorkflowCommand::Merge(_)
                | WorkflowCommand::Rebase(_)
                | WorkflowCommand::CherryPick(_)
                | WorkflowCommand::Revert(_)
        ) | Command::Core(CoreCommand::Reset(_) | CoreCommand::Switch(_))
            | Command::Daily(
                daily::DailyCommand::Rm(_)
                    | daily::DailyCommand::Mv(_)
                    | daily::DailyCommand::Restore(_)
            )
            | Command::TreePlumbing(
                tree_plumbing_cli::TreePlumbingCommand::ReadTree(_)
                    | tree_plumbing_cli::TreePlumbingCommand::UpdateIndex(_)
            )
    ) && let Some(repo) = external_git::discover(&directory)?
    {
        external_git::Hooks::new(
            &repo,
            &directory,
            &cli.options.config_overrides,
            &[rgit_core::write::Hook::PostIndexChange],
        )?;
    }
    let start = directory.clone();
    let overrides = cli.options.config_overrides.clone();
    transport::with_promisor_options(
        move || {
            transport_options(&start, Some(&overrides))
                .map_err(|error| std::io::Error::other(error.to_string()).into())
        },
        || {
            if matches!(
                cli.command,
                Command::Workflow(
                    WorkflowCommand::Add(_)
                        | WorkflowCommand::Stage(_)
                        | WorkflowCommand::Commit(_)
                        | WorkflowCommand::Checkout(_)
                        | WorkflowCommand::Merge(_)
                        | WorkflowCommand::Rebase(_)
                ) | Command::Transport(TransportCommand::Clone(_))
                    | Command::Core(
                        CoreCommand::Switch(_)
                            | CoreCommand::Reset(_)
                            | CoreCommand::Status(_)
                            | CoreCommand::Diff(_)
                    )
                    | Command::Daily(daily::DailyCommand::Restore(_))
                    | Command::Investigation(investigation::InvestigationCommand::Archive(_))
                    | Command::Patch(
                        patch_cli::PatchCommand::Apply(_) | patch_cli::PatchCommand::Am(_)
                    )
            ) || matches!(&cli.command, Command::Object(object) if object.is_checkout_index())
                || matches!(&cli.command, Command::Worktrees(args) if args.is_add())
            {
                let overrides = cli.options.config_overrides.clone();
                rgit_core::filter::with_launcher(
                    directory.clone(),
                    overrides.clone(),
                    external_git::FilterLauncher { overrides },
                    || {
                        if matches!(
                            cli.command,
                            Command::Core(CoreCommand::Status(_) | CoreCommand::Diff(_))
                        ) {
                            rgit_core::fsmonitor::with_hook(
                                directory.clone(),
                                cli.options.config_overrides.clone(),
                                external_git::FsmonitorHook,
                                || run_in_directory(cli, directory, &mut out, &mut err),
                            )
                        } else {
                            run_in_directory(cli, directory, &mut out, &mut err)
                        }
                    },
                )
            } else {
                run_in_directory(cli, directory, &mut out, &mut err)
            }
        },
    )
}

fn run_in_directory(
    cli: Cli,
    directory: PathBuf,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    rgit_core::write::LocalRepository::with_checkout_directory(directory.clone(), || {
        if matches!(
            cli.command,
            Command::Core(CoreCommand::Status(_))
                | Command::Workflow(WorkflowCommand::Add(_) | WorkflowCommand::Stage(_))
                | Command::Listing(ergonomics_cli::ListingCommand::LsFiles(_))
        ) || matches!(&cli.command, Command::MetadataQuery(meta) if meta.is_check_ignore())
        {
            rgit_core::store::ignore::with_config(
                directory.clone(),
                cli.options.config_overrides.clone(),
                || run_command(cli, directory, out, err),
            )
        } else {
            run_command(cli, directory, out, err)
        }
    })
}

#[cold]
#[inline(never)]
fn dispatch_other_commands(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<u8>> {
    if let Some(code) = server_cli::run(command, directory, overrides, out)? {
        return Ok(Some(code));
    }
    if let Some(code) = credential_cli::run(command, directory, overrides, out)? {
        return Ok(Some(code));
    }
    if let Some(code) = power_cli::run(command, directory, overrides, out)? {
        return Ok(Some(code));
    }
    if let Some(code) = history_cli::run(command, directory, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = query_cli::run(command, directory, overrides, out, err)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Command::Worktrees(cmd) = command {
        return worktree_cli::run(cmd, directory, out).map(Some);
    }
    match run_local(command, directory, overrides, out, err) {
        Err(error)
            if matches!(
                command,
                Command::Core(CoreCommand::Switch(_))
                    | Command::Workflow(WorkflowCommand::Checkout(_))
            ) && error
                .downcast_ref::<rgit_core::Error>()
                .is_some_and(rgit_core::Error::is_checkout_conflict) =>
        {
            diagnostic!("error: {error}");
            return Ok(Some(1));
        }
        result => {
            if let Some(code) = result? {
                return Ok(Some(code));
            }
        }
    }
    if let Some(code) = run_transport(command, directory, overrides, out)? {
        return Ok(Some(code));
    }
    if let Some(code) = daily::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = investigation::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = tree_plumbing_cli::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = plumbing_cli::run(command, directory, overrides, out, err)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = pack_plumbing_cli::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = patch_cli::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = ergonomics_cli::run(command, directory, overrides, out)? {
        out.flush()?;
        return Ok(Some(code));
    }
    if let Some(code) = signing_cli::run(command, directory, overrides, out)? {
        return Ok(Some(code));
    }
    if let Some(code) = fast_io::run(command, directory, out, err)? {
        return Ok(Some(code));
    }
    Ok(None)
}

fn run_command(
    cli: Cli,
    directory: PathBuf,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let overrides = cli.options.config_overrides.as_slice();
    if let Command::Workflow(WorkflowCommand::Init(args)) = &cli.command {
        let InitArgs {
            quiet,
            bare,
            initial_branch,
            shared,
            object_format,
            ref_format,
            target,
        } = args.as_ref();
        let settings = external_git::settings(&directory, None, overrides)?;
        let default = |key: &[u8]| {
            external_git::setting(&settings, b"init", None, key)
                .and_then(|setting| setting.entry.value.as_deref())
        };
        let hash_env = rgit_core::environment::var_os("GIT_DEFAULT_HASH");
        let ref_env = rgit_core::environment::var_os("GIT_DEFAULT_REF_FORMAT");
        let hash = object_format
            .as_deref()
            .map(str::as_bytes)
            .or_else(|| hash_env.as_ref().map(|v| v.as_encoded_bytes()))
            .or_else(|| default(b"defaultobjectformat"))
            .unwrap_or(b"sha1");
        let storage = match ref_format {
            Some(format) => (*format).into(),
            None => match ref_env
                .as_ref()
                .map(|v| v.as_encoded_bytes())
                .or_else(|| default(b"defaultrefformat"))
            {
                Some(b"reftable") => RefFormat::Reftable,
                None | Some(b"files") => RefFormat::Files,
                Some(_) => return Err("unknown reference format".into()),
            },
        };
        let options = InitOptions {
            bare: *bare,
            object_format: match hash {
                b"sha1" => ObjectFormat::Sha1,
                b"sha256" => ObjectFormat::Sha256,
                other => {
                    return Err(format!("unknown hash algorithm '{}'", BStr::new(other)).into());
                }
            },
            initial_branch: match initial_branch {
                Some(branch) => os_bytes(branch)?.to_vec(),
                None => metadata_cli::default_branch(&settings),
            },
        };
        let target = target
            .as_ref()
            .map_or_else(|| directory.clone(), |path| directory.join(path));
        let repo =
            rgit_core::write::init_with_sharing(&target, &options, storage, shared.as_deref())?;
        if !quiet {
            out.write_all(b"Initialized empty Git repository in ")?;
            // Same absolute form as `rev-parse --absolute-git-dir` (forward
            // slashes on Windows, as C Git prints), followed by `/`.
            let mut git_dir = Vec::new();
            write_path(&mut git_dir, repo.git_dir())?;
            git_dir.pop();
            out.write_all(&git_dir)?;
            out.write_all(b"/\n")?;
        }
        out.flush()?;
        return Ok(0);
    }
    if let Command::Workflow(WorkflowCommand::Replay(args)) = &cli.command {
        let repo = Repository::discover_scripting(&directory)?;
        let target = match (&args.onto, &args.advance) {
            (Some(newbase), None) => {
                rgit_core::replay::ReplayTarget::Onto(os_bytes(newbase)?.to_vec())
            }
            (None, Some(branch)) => {
                rgit_core::replay::ReplayTarget::Advance(os_bytes(branch)?.to_vec())
            }
            _ => return Err("replay requires exactly one of --onto or --advance".into()),
        };
        let ref_action = match args.ref_action {
            ReplayRefActionArg::Print => rgit_core::replay::ReplayRefAction::Print,
            ReplayRefActionArg::Update => rgit_core::replay::ReplayRefAction::Update,
        };
        let mut ranges = Vec::with_capacity(args.ranges.len());
        for range in &args.ranges {
            ranges.push(os_bytes(range)?.to_vec());
        }
        let settings = repo.config_stack(&directory, None, true, overrides)?;
        let now: i64 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            .try_into()?;
        let committer = identity_with_stack(&repo, "COMMITTER", now, &settings).ok();
        let options = rgit_core::replay::ReplayOptions {
            target,
            contained: args.contained,
            ref_action,
            ranges,
            committer,
        };
        return match repo.replay_commits(&options)? {
            rgit_core::replay::ReplayOutcome::Conflict => Ok(1),
            rgit_core::replay::ReplayOutcome::Clean(updates) => {
                if ref_action == rgit_core::replay::ReplayRefAction::Print {
                    for update in updates {
                        out.write_all(b"update ")?;
                        out.write_all(&update.name)?;
                        writeln!(out, " {} {}", update.new_id, update.old_id)?;
                    }
                    out.flush()?;
                }
                Ok(0)
            }
        };
    }
    // Fast-path hot worktree/listing/checkout variants directly so they do not
    // fault in `.text` pages from unrelated command families, while preserving
    // the exact original dispatch order for every other subcommand.
    match &cli.command {
        Command::Listing(_) => {
            if let Some(code) = ergonomics_cli::run(&cli.command, &directory, overrides, out)? {
                out.flush()?;
                return Ok(code);
            }
        }
        Command::Core(CoreCommand::Status(_) | CoreCommand::Diff(_)) => {}
        Command::Workflow(WorkflowCommand::Add(_) | WorkflowCommand::Checkout(_)) => {
            match run_local(&cli.command, &directory, overrides, out, err) {
                Err(error)
                    if matches!(
                        &cli.command,
                        Command::Workflow(WorkflowCommand::Checkout(_))
                    ) && error
                        .downcast_ref::<rgit_core::Error>()
                        .is_some_and(rgit_core::Error::is_checkout_conflict) =>
                {
                    diagnostic!("error: {error}");
                    return Ok(1);
                }
                result => {
                    if let Some(code) = result? {
                        return Ok(code);
                    }
                }
            }
        }
        _ => {
            if let Some(code) =
                dispatch_other_commands(&cli.command, &directory, overrides, out, err)?
            {
                return Ok(code);
            }
        }
    }
    if let Command::Core(CoreCommand::Diff(args)) = &cli.command {
        return args.run(&directory, overrides, out);
    }
    if let Command::Workflow(WorkflowCommand::Refs { action }) = &cli.command {
        match action {
            RefsCommand::List(args) => return args.run(directory.as_path(), overrides, out, err),
            RefsCommand::Exists(args) => {
                return ergonomics_cli::ref_exists(
                    &Repository::discover_scripting(&directory)?,
                    &args.name,
                );
            }
            RefsCommand::Create(_) | RefsCommand::Delete(_) | RefsCommand::Rename(_) => {
                return plumbing_cli::change_ref(&directory, action);
            }
            RefsCommand::Optimize(args) => {
                let repo = Repository::discover_history(&directory)?;
                return args.run(&repo, &directory, overrides);
            }
            RefsCommand::Verify { verbose, .. } => {
                let result = Repository::discover_scripting(&directory)
                    .and_then(|repo| repo.verify_refs(verbose.is_verbose()));
                return match result {
                    Ok((valid, messages)) => {
                        for message in messages {
                            writeln!(err, "{message}")?;
                        }
                        Ok(if valid { 0 } else { 255 })
                    }
                    Err(rgit_core::Error::Store(error))
                        if matches!(*error, rgit_core::store::Error::NotRepository(_)) =>
                    {
                        Err(rgit_core::Error::Store(error).into())
                    }
                    Err(error) => {
                        writeln!(err, "error: reference database: {error}")?;
                        Ok(255)
                    }
                };
            }
            RefsCommand::Update(args) => {
                let repo = Repository::discover_scripting(&directory)?;
                plumbing_cli::update_ref(&repo, args, out, true)?;
                out.flush()?;
                return Ok(0);
            }
            RefsCommand::Migrate { .. } => {}
        }
    }
    let repo = match cli.command {
        Command::Core(CoreCommand::Status(_)) | Command::Workflow(WorkflowCommand::Refs { .. }) => {
            Repository::discover_history(&directory)?
        }
        Command::Core(CoreCommand::Rerere(_))
        | Command::Workflow(WorkflowCommand::Merge(_))
        | Command::Workflow(WorkflowCommand::CherryPick(_))
        | Command::Workflow(WorkflowCommand::Revert(_))
        | Command::Workflow(WorkflowCommand::Rebase(_))
        | Command::Workflow(WorkflowCommand::History(_))
        | Command::Workflow(WorkflowCommand::Add(_) | WorkflowCommand::Stage(_))
        | Command::Workflow(WorkflowCommand::Commit(_)) => {
            Repository::discover_integration(&directory)?
        }
        Command::Core(CoreCommand::Prune(_)) => rgit_core::maintenance::discover(&directory)?,
        _ if maintenance::supported(&cli.command) => rgit_core::maintenance::discover(&directory)?,
        _ => Repository::discover(&directory)?,
    };
    if matches!(
        cli.command,
        Command::Core(CoreCommand::Status(_))
            | Command::Workflow(WorkflowCommand::Add(_) | WorkflowCommand::Stage(_))
    ) {
        repo.prepare_excludes()?;
    }
    if let Some(code) = maintenance::run(&cli.command, &repo, &directory, overrides, out)? {
        return Ok(code);
    }
    match cli.command {
        Command::Transfer(_) => unreachable!("transfer command was handled above"),
        Command::External(_) => unreachable!("external command was handled by dispatch"),
        Command::TreePlumbing(_) => unreachable!("tree plumbing command was handled above"),
        Command::Patch(_) => unreachable!("patch command was handled above"),
        Command::Investigation(_) => unreachable!("investigation command was handled above"),
        Command::Object(_)
        | Command::ObjectTools(_)
        | Command::Listing(_)
        | Command::PackPlumbing(_) => {
            unreachable!("plumbing command was handled above")
        }

        Command::Core(CoreCommand::Prune(args)) => {
            return maintenance_cli::prune(&repo, &directory, overrides, &args, out, err);
        }
        Command::Maintenance(_) => unreachable!("maintenance was handled above"),
        Command::Power(_) => unreachable!("maintainer command was handled above"),
        Command::Workflow(WorkflowCommand::Init(_))
        | Command::Workflow(WorkflowCommand::Replay(_))
        | Command::Transport(_)
        | Command::Core(CoreCommand::Branch(_) | CoreCommand::Switch(_) | CoreCommand::Reset(_))
        | Command::Workflow(WorkflowCommand::Checkout(_))
        | Command::Worktrees(_)
        | Command::History(_)
        | Command::Daily(_)
        | Command::Signing(_) => unreachable!("handled before discovery"),
        Command::Core(CoreCommand::Rerere(args)) => {
            use rgit_core::write::RerereAction;
            let paths;
            let action = match args.action {
                None => RerereAction::Run,
                Some(RerereCommand::Status) => RerereAction::Status,
                Some(RerereCommand::Diff) => RerereAction::Diff,
                Some(RerereCommand::Remaining) => RerereAction::Remaining,
                Some(RerereCommand::Clear) => RerereAction::Clear,
                Some(RerereCommand::Forget { paths: supplied }) => {
                    paths = investigation::paths(&repo, &directory, &supplied)?;
                    RerereAction::Forget(&paths)
                }
                Some(RerereCommand::Gc) => RerereAction::Gc,
            };
            out.write_all(&repo.rerere(action)?)?;
        }
        Command::Workflow(WorkflowCommand::Merge(args)) => {
            repo.work_dir()
                .ok_or("this operation must be run in a work tree")?;
            let mut args = *args;
            let settings = external_git::settings(&directory, Some(&repo), overrides)?;
            if args.action.target.is_empty()
                && !args.action.resume
                && !args.action.abort
                && !args.options.quit
            {
                use external_git::setting;
                if let Some(setting) = setting(&settings, b"merge", None, b"defaulttoupstream")
                    && !setting.entry.boolean()?
                {
                    return Err("No commit specified and merge.defaultToUpstream not set.".into());
                }
                for upstream in repo.default_merge_targets(&settings)? {
                    args.action
                        .target
                        .push(native_path(&upstream)?.into_os_string());
                }
            }
            let (policy, rename_threshold) = merge_cli::configure(&repo, &settings, &mut args)?;
            let MergeArgs {
                options,
                verify,
                message,
                action,
                strategy,
                ..
            } = args;
            let MergeActionArgs {
                quiet,
                verbose,
                resume,
                abort,
                squash,
                target,
            } = action;
            let quiet = quiet.is_quiet();
            let _verbose = verbose.is_verbose();
            let MergeOptions {
                progress,
                signoff,
                quit,
                no_commit,
                ..
            } = options;
            let MergeVerifyArgs {
                allow_unrelated_histories,
                no_verify,
                verify_signatures,
                no_verify_signatures,
            } = verify;
            let MergeMessageArgs {
                messages,
                file,
                log,
                no_log,
                stat,
                ..
            } = *message;
            let no_stat = stat.choice() == Some(false);
            let force_stat = stat.choice() == Some(true);
            if quit {
                repo.quit_merge()?;
                return Ok(0);
            }
            let (mut request, identity_error) = merge_request(&repo, &settings, &messages)?;
            if let Some(path) = file {
                let input = if path == Path::new("-") {
                    power_cli::read_bounded(crate::runner::stdin(), "merge message")?
                } else {
                    power_cli::read_bounded(
                        std::fs::File::open(directory.join(path))?,
                        "merge message",
                    )?
                };
                request.message.extend_from_slice(&input);
                request.message = stripspace(&request.message);
                if request.message.is_empty() || request.message.contains(&0) {
                    return Err("invalid merge message".into());
                }
            }
            let mut subtree = None;
            let mut other = Vec::new();
            for value in strategy.options.values {
                let bytes = os_bytes(&value)?;
                if bytes == b"subtree" {
                    subtree = Some(Vec::new());
                } else if let Some(prefix) = bytes.strip_prefix(b"subtree=") {
                    subtree = Some(prefix.to_vec());
                } else {
                    other.push(value);
                }
            }
            let mut merge_settings = rgit_core::write::MergeSettings {
                reflog_action: rgit_core::environment::var_os("GIT_REFLOG_ACTION")
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(|bytes| bytes.to_vec()),
                signoff,
                subtree,
                strategy: strategy
                    .name
                    .as_deref()
                    .map(|name| -> Result<_> {
                        Ok(rgit_core::write::MergeStrategy::parse(os_bytes(name)?)?)
                    })
                    .transpose()?
                    .unwrap_or_default(),
                options: StrategyOptionArgs { values: other }.parse()?,
                rename_threshold,
                squash: None,
                no_commit,
                allow_unrelated_histories,
            };
            if squash {
                merge_settings.squash = Some(power_cli::squash_message(
                    &repo, &directory, overrides, &target,
                )?);
            }
            let runner = if abort {
                None
            } else {
                Some(external_git::Hooks::new(
                    &repo,
                    &directory,
                    overrides,
                    &MERGE_HOOKS,
                )?)
            };
            let hooks = runner
                .as_ref()
                .filter(|runner| runner.any())
                .map(|runner| rgit_core::write::CommitHooks { runner, no_verify });
            let show_forward = !quiet
                && progress
                && !squash
                && target.len() == 1
                && policy == rgit_core::write::MergePolicy::FastForwardOnly;
            let show_stat = show_forward
                && (force_stat || !no_stat && repo.config_bool("merge.stat")?.unwrap_or(true));
            let mut prepared_stat = None;
            let old = show_forward
                .then(|| repo.resolve(BStr::new(b"HEAD")))
                .transpose()?;
            let old_for_stat = (!show_forward && force_stat && !quiet && !squash)
                .then(|| repo.resolve(BStr::new(b"HEAD")))
                .transpose()?;
            let result = if !target.is_empty() {
                let targets = target
                    .iter()
                    .map(|target| os_bytes(target).map(AsRef::<[u8]>::as_ref))
                    .collect::<Result<Vec<_>>>()?;
                let limit = power_cli::merge_log_limit(&settings, log, no_log)?;
                if !squash && limit > 0 {
                    power_cli::local_merge_log(
                        &repo,
                        &settings,
                        &targets,
                        limit,
                        &mut request.message,
                    )?;
                }
                let verify = verify_signatures
                    || (!no_verify_signatures
                        && external_git::setting(&settings, b"merge", None, b"verifysignatures")
                            .map(|s| s.entry.boolean())
                            .transpose()?
                            .unwrap_or(false));
                let result = if verify {
                    let launcher = external_git::GpgLauncher {
                        repo: &repo,
                        settings: &settings,
                    };
                    let mut verifier = signing_cli::verifier(
                        &repo,
                        &launcher,
                        rgit_core::signing::gpg::Trust::Marginal,
                    )?;
                    repo.merge_heads_with_request(
                        &targets,
                        policy,
                        &request,
                        hooks,
                        Some(&mut verifier),
                        &merge_settings,
                        &mut |_, _| {},
                    )
                } else {
                    let candidate = if show_stat
                        && hooks.is_none()
                        && overrides.is_empty()
                        && repo.can_overlap_tree_diff()
                    {
                        old.zip(rgit_core::ObjectId::from_hex(targets[0]).ok())
                    } else {
                        None
                    };
                    std::thread::scope(|scope| {
                        let mut stat = None;
                        let result = repo.merge_heads_with_request(
                            &targets,
                            policy,
                            &request,
                            hooks,
                            None,
                            &merge_settings,
                            &mut |base, end| {
                                if candidate == Some((base, end)) {
                                    let repo = &repo;
                                    stat = std::thread::Builder::new()
                                        .spawn_scoped(scope, move || {
                                            let mut text = Vec::new();
                                            power_cli::append_diffstat(
                                                repo, base, end, false, &mut text,
                                            )
                                            .ok()?;
                                            Some((end, text))
                                        })
                                        .ok();
                                }
                            },
                        );
                        prepared_stat = stat.and_then(|worker| worker.join().ok().flatten());
                        result
                    })
                };
                let result = match result {
                    Err(rgit_core::Error::OctopusConflict) => {
                        diagnostic!("{}", rgit_core::Error::OctopusConflict);
                        return Ok(1);
                    }
                    Err(error) if error.is_missing_commit_identity() => {
                        return Err(identity_error.unwrap_or_else(|| error.into()));
                    }
                    Err(error) => {
                        if let Some((path, fast_forward)) = error.untracked_merge_path() {
                            let mut err = crate::runner::Stderr;
                            writeln!(
                                err,
                                "error: The following untracked working tree files would be overwritten by merge:"
                            )?;
                            err.write_all(b"\t")?;
                            write_entry_path(&mut err, path, false, false)?;
                            writeln!(
                                err,
                                "Please move or remove them before you merge.\nAborting"
                            )?;
                            if !fast_forward {
                                writeln!(err, "Merge with strategy ort failed.")?;
                            }
                            return Ok(if fast_forward { 1 } else { 2 });
                        }
                        return Err(error.into());
                    }
                    Ok(outcome) => outcome,
                };
                if squash {
                    if result == HistoryOutcome::UpToDate {
                        if !quiet {
                            writeln!(out, "Already up to date. (nothing to squash)")?;
                            out.flush()?;
                        }
                        return Ok(0);
                    }
                    writeln!(out, "Squash commit -- not updating HEAD")?;
                }
                result
            } else {
                let recovery = RecoveryArgs {
                    autoupdate: RerereAutoupdate::default(),
                    resume,
                    skip: false,
                    abort,
                };
                match repo.recover_merge_with_request(
                    recovery
                        .action()
                        .ok_or("merge requires a target or recovery action")?,
                    &request,
                    hooks,
                ) {
                    Err(error) if error.is_missing_commit_identity() => {
                        return Err(identity_error.unwrap_or_else(|| error.into()));
                    }
                    result => result?,
                }
            };
            if result == HistoryOutcome::Paused {
                diagnostic!("Automatic merge went well; stopped before committing as requested");
                return Ok(0);
            }
            if let Some(old) = old
                && result == HistoryOutcome::Complete
            {
                let new = repo.resolve(BStr::new(b"HEAD"))?;
                let mut ids = repo.abbreviations(None)?;
                writeln!(
                    out,
                    "Updating {}..{}",
                    ids.abbreviate(old)?,
                    ids.abbreviate(new)?
                )?;
                writeln!(out, "Fast-forward")?;
                if show_stat {
                    if let Some((_, text)) = prepared_stat.filter(|(end, _)| *end == new) {
                        out.write_all(&text)?;
                    } else {
                        let mut text = Vec::new();
                        power_cli::append_diffstat(&repo, old, new, false, &mut text)?;
                        out.write_all(&text)?;
                    }
                }
            } else if let Some(old) = old_for_stat
                && result == HistoryOutcome::Complete
            {
                let new = repo.resolve(BStr::new(b"HEAD"))?;
                if old != new {
                    let mut text = Vec::new();
                    power_cli::append_diffstat(&repo, old, new, false, &mut text)?;
                    out.write_all(&text)?;
                }
            }
            if quiet && result == HistoryOutcome::UpToDate {
                return Ok(0);
            }
            return print_history(out, result, "merge");
        }
        Command::Workflow(WorkflowCommand::CherryPick(args)) => {
            return run_replay(
                out,
                &repo,
                HistoryKind::CherryPick,
                *args,
                &directory,
                overrides,
            );
        }
        Command::Workflow(WorkflowCommand::Revert(args)) => {
            return run_replay(
                out,
                &repo,
                HistoryKind::Revert,
                *args,
                &directory,
                overrides,
            );
        }
        Command::Workflow(WorkflowCommand::History(args)) => {
            return history_cli::run_edit(out, err, &repo, &args, &directory, overrides);
        }
        Command::Workflow(WorkflowCommand::Rebase(args)) => {
            let request = integration_request(&repo, &[])?;
            if args.quit {
                repo.quit_rebase(&request)?;
                return Ok(0);
            }
            if args.backend.apply {
                let reason = if args.backend.rebase_merges {
                    "--rebase-merges requires the merge backend"
                } else if args.empty_and_refs.update_refs {
                    "--update-refs requires the merge backend"
                } else if args.backend.merge
                    || args.interactive
                    || args.selection.autosquash
                    || args.empty_and_refs.empty.is_some()
                    || !args.strategy.values.is_empty()
                {
                    "apply options and merge options cannot be used together"
                } else {
                    "the apply rebase backend is unsupported"
                };
                diagnostic!("fatal: {reason}");
                return Ok(128);
            }
            let old_head_for_stat = if (args.replay.stat.choice() == Some(true)
                || (args.verbose.is_verbose() && args.replay.stat.choice() != Some(false)))
                && !args.quiet.is_quiet()
            {
                repo.resolve(BStr::new(b"HEAD")).ok()
            } else {
                None
            };
            let action = args.recovery.action();
            let settings = if action.is_none()
                || args.edit_todo
                || matches!(action, Some(HistoryAction::Continue | HistoryAction::Skip))
            {
                external_git::settings(&directory, Some(&repo), overrides)?
            } else {
                Vec::new()
            };
            let launcher = external_git::RebaseLauncher {
                repo: &repo,
                settings: &settings,
                overrides,
            };
            if args.edit_todo {
                repo.rebase_edit_todo(&request, &launcher)?;
                return Ok(0);
            }
            let runner = if matches!(action, Some(HistoryAction::Abort)) {
                None
            } else {
                use rgit_core::write::{Hook, HookRunner};
                let names: &[Hook] = if action.is_none() && !args.no_verify {
                    &[Hook::PreRebase, Hook::PostRewrite]
                } else {
                    &[Hook::PostRewrite]
                };
                let runner = external_git::Hooks::new(&repo, &directory, overrides, names)?;
                if runner.enabled(Hook::PreRebase) {
                    return Err("unsupported pre-rebase hook".into());
                }
                Some(runner)
            };
            let hooks = runner.as_ref().filter(|runner| runner.any()).map(|runner| {
                rgit_core::write::CommitHooks {
                    runner,
                    no_verify: false,
                }
            });
            let gpg = external_git::GpgLauncher {
                repo: &repo,
                settings: &settings,
            };
            let signing = signing_cli::configured(args.signing.mode()?, &gpg, b"commit", false)?;
            let result = if let Some(action) = action {
                repo.recover_history_signed(
                    HistoryKind::Rebase,
                    action,
                    &request,
                    hooks,
                    Some(&launcher),
                    signing,
                )?
            } else {
                fn arg(arg: &Option<OsString>) -> Result<Option<&[u8]>> {
                    Ok(arg.as_deref().map(os_bytes).transpose()?.map(AsRef::as_ref))
                }
                let (upstream, branch) = if args.selection.root {
                    (None, arg(&args.upstream_or_branch)?)
                } else {
                    (
                        arg(&args.upstream_or_branch)?
                            .or_else(|| args.interactive.then_some(b"@{upstream}".as_slice())),
                        arg(&args.branch)?,
                    )
                };
                let empty = match args
                    .empty_and_refs
                    .empty
                    .as_ref()
                    .map(|value| value.as_encoded_bytes())
                {
                    // C Git: -i implies --empty=stop.
                    None => args.interactive.then_some(EmptyMode::Stop),
                    Some(b"drop") => Some(EmptyMode::Drop),
                    Some(b"keep") => Some(EmptyMode::Keep),
                    Some(b"stop") => Some(EmptyMode::Stop),
                    Some(b"ask") => {
                        diagnostic!(
                            "warning: --empty=ask is deprecated; use '--empty=stop' instead."
                        );
                        Some(EmptyMode::Stop)
                    }
                    Some(other) => {
                        diagnostic!(
                            "fatal: unrecognized empty type '{}'; valid values are \"drop\", \"keep\", and \"stop\".",
                            String::from_utf8_lossy(other)
                        );
                        return Ok(128);
                    }
                };
                let update_refs =
                    if args.empty_and_refs.update_refs || args.empty_and_refs.no_update_refs {
                        args.empty_and_refs.update_refs
                    } else {
                        external_git::setting(&settings, b"rebase", None, b"updaterefs")
                            .map(|setting| setting.entry.boolean())
                            .transpose()?
                            .unwrap_or(false)
                    };
                let configured = |key| -> Result<bool> {
                    Ok(external_git::setting(&settings, b"rebase", None, key)
                        .map(|s| s.entry.boolean())
                        .transpose()?
                        .unwrap_or(false))
                };
                let mut trailers = Vec::new();
                if args.replay.signoff {
                    let who = &request.committer;
                    trailers.push(
                        [
                            b"Signed-off-by: ".as_slice(),
                            &who.name,
                            b" <",
                            &who.email,
                            b">",
                        ]
                        .concat(),
                    );
                }
                for value in &args.replay.trailer {
                    let bytes: &[u8] = os_bytes(value)?.as_ref();
                    trailers.push(bytes.to_vec());
                }
                let mut subtree = None;
                let mut strategy = Vec::new();
                for value in &args.strategy.values {
                    let bytes: &[u8] = os_bytes(value)?.as_ref();
                    if let Some(prefix) = bytes.strip_prefix(b"subtree=") {
                        subtree = Some(prefix.to_vec());
                    } else {
                        strategy.push(bytes);
                    }
                }
                let exec = args
                    .replay
                    .exec
                    .iter()
                    .map(|value| Ok(os_bytes(value)?.to_vec()))
                    .collect::<Result<Vec<_>>>()?;
                let needs_runner = args.interactive || !exec.is_empty();
                repo.rebase_with_runner(
                    RebaseOptions {
                        upstream,
                        branch,
                        exec,
                        interactive: args.interactive,
                        fix_whitespace: args.replay.whitespace.is_some(),
                        fork_point: args.selection.fork_point,
                        onto: arg(&args.selection.onto)?,
                        root: args.selection.root,
                        autosquash: args.selection.autosquash
                            || args.interactive
                                && !args.selection.no_autosquash
                                && configured(b"autosquash")?,
                        force: args.backend.force_rebase,
                        autostash: args.replay.autostash
                            || !args.replay.no_autostash && configured(b"autostash")?,
                        rebase_merges: args.backend.rebase_merges
                            || !args.backend.no_rebase_merges && configured(b"rebasemerges")?,
                        trailers,
                        signing,
                        keep_empty: !args.empty_and_refs.no_keep_empty,
                        update_refs,
                        subtree,
                        strategy: rgit_core::write::StrategyOptions::parse(strategy)?,
                        empty,
                    },
                    &request,
                    hooks,
                    needs_runner.then_some(&launcher as &dyn rgit_core::write::RebaseRunner),
                )?
            };
            if args.quiet.is_quiet() && matches!(result, HistoryOutcome::UpToDate) {
                return Ok(0);
            }
            if let Some(old) = old_head_for_stat
                && matches!(result, HistoryOutcome::Complete)
                && let Ok(new) = repo.resolve(BStr::new(b"HEAD"))
                && old != new
            {
                let filter = rgit_core::diff_options::DiffFilter::default();
                let request = rgit_core::DiffRequest {
                    dirstat_changes: false,
                    relative: b"",
                    pickaxe: Default::default(),
                    style: rgit_core::log_show::HistoryDiff::Stat,
                    renames: None,
                    similarity: Default::default(),
                    filter: &filter,
                    order: Default::default(),
                    content: rgit_core::diff_options::ContentDiff::default(),
                    raw: false,
                    check: false,
                    submodule: rgit_core::submodule::SubmoduleFormat::Short,
                    ignore_submodules: None,
                    whitespace: None,
                    combined: Default::default(),
                };
                if let Ok(report) =
                    repo.diff_report(rgit_core::DiffSource::TreesById(old, new), &[], &request)
                {
                    let _ = pretty::diff(out, &report.diff);
                }
            }
            return print_history(out, result, "rebase");
        }
        Command::Workflow(WorkflowCommand::Add(args) | WorkflowCommand::Stage(args)) => {
            let ergonomics_cli::AddArgs {
                mode,
                options,
                file,
                dry_run,
                paths,
            } = *args;
            let ergonomics_cli::AddMode {
                intent_to_add,
                no_warn_embedded_repo,
                patch,
                no_patch,
                interactive,
                update,
                all,
                force,
            } = mode;
            let patch = patch && !no_patch.no_patch;
            let ergonomics_cli::AddOptions {
                renormalize,
                chmod,
                resolved,
                verbose,
                ignore_errors,
                no_ignore_errors,
                sparse,
            } = *options;
            let paths = file.read(
                &directory,
                &paths,
                (patch || interactive).then_some("--interactive/--patch"),
            )?;
            if interactive && !patch {
                return interactive::add(&repo, &directory, &paths, out);
            }
            if !resolved && !patch && paths.is_empty() && !update && !all {
                writeln!(err, "Nothing specified, nothing added.")?;
                let settings = external_git::settings(&directory, Some(&repo), overrides)?;
                let advice = external_git::setting(&settings, b"advice", None, b"addemptypathspec");
                if !cli.options.no_advice
                    && advice
                        .map(|s| s.entry.boolean())
                        .transpose()?
                        .unwrap_or(true)
                {
                    writeln!(err, "hint: Maybe you wanted to say 'git add .'?")?;
                    if advice.is_none() {
                        writeln!(
                            err,
                            r#"hint: Disable this message with "git config set advice.addEmptyPathspec false""#
                        )?;
                    }
                }
                return Ok(0);
            }
            if patch {
                patch_cli::interactive(
                    &repo,
                    &directory,
                    &paths,
                    rgit_core::DiffSource::IndexToWorktree,
                    rgit_core::write::ApplyTarget::Index,
                    false,
                    out,
                )?;
                return Ok(0);
            }
            let prefix = worktree_prefix(&repo, &directory)?;
            let raw_paths = paths;
            let paths = pathspec_arguments(&repo, &prefix, &raw_paths)?;
            let magic = paths.iter().any(|path| {
                path.starts_with(b":") || path.iter().any(|byte| b"*?[\\".contains(byte))
            });
            let options = rgit_core::write::AddOptions {
                intent_to_add,
                resolve_unmerged: !paths.is_empty() || update || all,
                update,
                all,
                force,
                renormalize,
                resolved,
                chmod: chmod.map(|mode| mode == "+x"),
                ignore_errors: ignore_errors
                    || !no_ignore_errors && repo.config_bool("add.ignoreErrors")?.unwrap_or(false),
                sparse,
            };
            let root = repo
                .work_dir()
                .ok_or("this operation must be run in a work tree")?;
            let mut literal = Vec::with_capacity(paths.len());
            for path in &paths {
                match path.strip_suffix(b"/").filter(|_| !magic) {
                    Some(directory) => {
                        // `path/` must be a directory, as in C Git.
                        let on_disk = root.join(
                            std::str::from_utf8(directory)
                                .ok()
                                .map(PathBuf::from)
                                .map_or_else(|| native_path(directory), Ok)?,
                        );
                        if !std::fs::symlink_metadata(&on_disk).is_ok_and(|m| m.is_dir()) {
                            return Err(format!(
                                "pathspec '{}' did not match any files",
                                BStr::new(path)
                            )
                            .into());
                        }
                        literal.push(BStr::new(directory));
                    }
                    None => literal.push(BStr::new(path)),
                }
            }
            let result = if dry_run {
                repo.preview_add(&literal, options)
            } else {
                repo.add_with_options(&literal, options)
            };
            if let Err(rgit_core::Error::Other(error)) = &result
                && let Some(refusal) = error.downcast_ref::<rgit_core::write::AddRefusal>()
            {
                use rgit_core::write::AddRefusal;
                match refusal {
                    AddRefusal::Ignored(path) => {
                        diagnostic!(
                            "The following paths are ignored by one of your .gitignore files:"
                        );
                        diagnostic!("{}", BStr::new(path));
                        return Ok(1);
                    }
                    AddRefusal::SkipWorktree(path) => {
                        diagnostic!(
                            "The following paths and/or pathspecs matched paths that exist\noutside of your sparse-checkout definition, so will not be\nupdated in the index:"
                        );
                        diagnostic!("{}", BStr::new(path));
                        diagnostic!(
                            "hint: If you intend to update such entries, try one of the following:"
                        );
                        diagnostic!("hint: * Use the --sparse option.");
                        diagnostic!("hint: * Disable or modify the sparsity rules.");
                        return Ok(1);
                    }
                    AddRefusal::PathspecNoMatch(path) if magic => {
                        let original = paths
                            .iter()
                            .position(|candidate| candidate == path)
                            .and_then(|at| raw_paths.get(at))
                            .map_or_else(
                                || BStr::new(path).to_string(),
                                |raw| raw.to_string_lossy().into_owned(),
                            );
                        return Err(format!("pathspec '{original}' did not match any files").into());
                    }
                    _ => {}
                }
            }
            let outcome = result?;
            if dry_run || verbose {
                for (verb, names) in [("remove", outcome.removed), ("add", outcome.staged)] {
                    for name in names {
                        write!(out, "{verb} '")?;
                        out.write_all(&name)?;
                        writeln!(out, "'")?;
                    }
                }
            }
            if !dry_run && !no_warn_embedded_repo {
                for path in outcome.embedded {
                    diagnostic!(
                        "warning: adding embedded git repository: {}",
                        BStr::new(&path)
                    );
                }
            }
            for (path, reason) in outcome.warnings {
                line_ending_warning(&path, reason);
            }
            if !outcome.skipped.is_empty() {
                for (path, reason) in outcome.skipped {
                    diagnostic!("error: {}: {reason}", BStr::new(&path));
                }
                return Ok(1);
            }
        }
        Command::Workflow(WorkflowCommand::Commit(args)) => {
            let CommitArgs {
                options,
                input,
                preview,
                allow_empty,
                quiet,
            } = *args;
            let quiet = quiet.is_quiet();
            let CommitOptions {
                file,
                paths,
                include,
                only,
                patch,
                no_patch,
                interactive,
                signing,
                no_verify,
                all,
                fixup,
                squash,
                messages,
                amend,
            } = *options;
            let patch = patch && !no_patch.no_patch;
            let allow_empty = allow_empty && !preview.no_allow_empty;
            let no_verify = no_verify && !preview.verify;
            let conflict = if all {
                Some("-a")
            } else if patch || interactive {
                Some("--interactive/--patch")
            } else {
                None
            };
            let paths = file.read(&directory, &paths, conflict)?;
            if interactive && !patch {
                return Err("interactive commit is unsupported".into());
            }
            if patch && (include || only || all || fixup.is_some() || squash.is_some()) {
                return Err("cannot combine --patch with another commit selection".into());
            }
            if all && (include || only || !paths.is_empty()) {
                return Err("cannot combine -a with paths, --include or --only".into());
            }
            let reword = fixup
                .as_ref()
                .is_some_and(|s| s.as_encoded_bytes().starts_with(b"reword:"));
            if reword && (only || include || all || !paths.is_empty()) {
                return Err("cannot combine --fixup=reword: with path or index selection".into());
            }
            let only = only || reword;
            let allow_empty = allow_empty || reword;
            if paths.is_empty() && (include || (only && !amend && !allow_empty)) {
                return Err("No paths with --include/--only does not make sense.".into());
            }
            // Patch pathspecs limit hunk selection, not the subsequent commit.
            let specs = if patch {
                Vec::new()
            } else if paths.is_empty() && only {
                // --only --amend without operands reuses HEAD's tree. A
                // negative match-all selects no worktree paths.
                vec![b":(exclude).".to_vec()]
            } else if paths.is_empty() {
                Vec::new()
            } else {
                pathspec_arguments(&repo, &worktree_prefix(&repo, &directory)?, &paths)?
            };
            if preview.dry_run
                || preview.short
                || preview.porcelain.is_some()
                || preview.long
                || preview.nul.nul
            {
                let mut status_argv = vec![OsString::from("rgit"), OsString::from("status")];
                if let Some(p) = &preview.porcelain {
                    status_argv.push(OsString::from(format!("--porcelain={p}")));
                } else if preview.short {
                    status_argv.push(OsString::from("--short"));
                } else if preview.long {
                    status_argv.push(OsString::from("--long"));
                }
                if preview.branch {
                    status_argv.push(OsString::from("--branch"));
                }
                if preview.no_branch {
                    status_argv.push(OsString::from("--no-branch"));
                }
                if preview.nul.nul {
                    status_argv.push(OsString::from("-z"));
                }
                if let Some(u) = &preview.untracked_files {
                    status_argv.push(OsString::from(format!("--untracked-files={u}")));
                }
                if preview.ahead_behind {
                    status_argv.push(OsString::from("--ahead-behind"));
                }
                if preview.no_ahead_behind {
                    status_argv.push(OsString::from("--no-ahead-behind"));
                }
                if patch {
                    return Err("interactive commit preview is unsupported".into());
                }
                let parsed = Cli::try_parse_from(status_argv)?;
                if let Command::Core(CoreCommand::Status(status_args)) = parsed.command {
                    let changed = status_cli::run_selected(
                        *status_args,
                        &repo,
                        &directory,
                        overrides,
                        cli.options.no_advice,
                        out,
                        Some(rgit_core::write::CommitSelection {
                            all,
                            paths: &specs,
                            include,
                            ..Default::default()
                        }),
                    )?;
                    return Ok(u8::from(!(changed || allow_empty || amend)));
                }
                return Err("invalid status preview".into());
            }
            if (all || !specs.is_empty()) && repo.recover_commit_all()? {
                return Ok(0);
            }
            // Resolve every input before the library writes anything.
            // One clock reading so a defaulted author and committer agree.
            let now: i64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                .try_into()?;
            let settings = external_git::settings(&directory, Some(&repo), overrides)?;
            let identity = |role| identity_with_stack(&repo, role, now, &settings);
            let committer = identity("COMMITTER")?;
            let context = commit_cli::Context {
                repo: &repo,
                directory: &directory,
                settings: &settings,
                overrides,
                no_advice: cli.options.no_advice,
                amend,
                committer: &committer,
                now,
            };
            let Some(commit_cli::Prepared { author, message }) =
                context.prepare(&input, &messages, fixup.as_deref(), squash.as_deref())?
            else {
                return Ok(1);
            };
            let launcher = external_git::GpgLauncher {
                repo: &repo,
                settings: &settings,
            };
            let signing = signing_cli::configured(signing.mode()?, &launcher, b"commit", false)?;
            let runner = external_git::Hooks::new(&repo, &directory, overrides, &COMMIT_HOOKS)?;
            let hooks = runner.any().then_some(rgit_core::write::CommitHooks {
                runner: &runner,
                no_verify,
            });
            if patch {
                patch_cli::interactive(
                    &repo,
                    &directory,
                    &paths,
                    rgit_core::DiffSource::IndexToWorktree,
                    rgit_core::write::ApplyTarget::Index,
                    false,
                    out,
                )?;
            }
            let selection = rgit_core::write::CommitSelection {
                all,
                paths: &specs,
                include,
                reject_empty_amend: !allow_empty,
            };
            let result = if amend {
                repo.amend_selected(
                    &AmendRequest {
                        message,
                        author,
                        committer,
                    },
                    selection,
                    signing,
                    hooks,
                )
            } else {
                repo.commit_selected(
                    &CommitRequest {
                        message: message.unwrap_or_default(),
                        author: author.ok_or("missing commit author")?,
                        committer,
                        allow_empty,
                    },
                    selection,
                    signing,
                    hooks,
                )
            };
            if let Err(rgit_core::Error::Other(inner)) = &result
                && let Some(rgit_core::write::AddRefusal::PathspecNoMatch(item)) =
                    inner.downcast_ref()
            {
                let error = rgit_core::Error::Other(Box::new(rgit_core::write::PathspecNoMatch(
                    item.clone(),
                )));
                return Err(pathspec_no_match(error, &specs, &paths, false));
            }
            if (patch || amend || !specs.is_empty())
                && matches!(result, Err(rgit_core::Error::NothingToCommit))
            {
                return Ok(1);
            }
            let (outcome, message) = result?;
            if !quiet {
                let reference = outcome.reference.as_slice();
                let branch = reference
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(b"detached HEAD");
                let id = outcome.id.to_string();
                out.write_all(b"[")?;
                out.write_all(branch)?;
                if outcome.parent.is_none() {
                    out.write_all(b" (root-commit)")?;
                }
                write!(out, " {}] ", &id[..7])?;
                let subject = message.split(|&byte| byte == b'\n').next().unwrap_or(b"");
                out.write_all(subject)?;
                out.write_all(b"\n")?;
                // Publication has succeeded. A display failure must not
                // report a failed commit to the caller.
                match repo.commit_summary(&outcome) {
                    Ok(report) => {
                        pretty::shortstat(out, &report.diff.stats)?;
                        diff_cli::write_summary(out, &report.raw)?;
                    }
                    Err(error) => writeln!(err, "warning: cannot summarize commit: {error}")?,
                }
            }
        }
        Command::Metadata(_)
        | Command::MetadataQuery(_)
        | Command::Core(CoreCommand::RevList(_) | CoreCommand::SparseCheckout { .. }) => {
            unreachable!("query command was handled above")
        }
        Command::Workflow(WorkflowCommand::Refs {
            action:
                RefsCommand::Migrate {
                    ref_format,
                    dry_run,
                },
        }) => {
            if repo.ref_format_name()
                == match ref_format {
                    RefFormatArg::Files => "files",
                    RefFormatArg::Reftable => "reftable",
                }
            {
                writeln!(
                    err,
                    "error: repository already uses '{}' format",
                    repo.ref_format_name()
                )?;
                return Ok(255);
            }
            repo.migrate_refs(ref_format.into(), dry_run)?;
        }
        Command::Workflow(WorkflowCommand::Refs { .. }) => {
            unreachable!("reference scripting command was handled above")
        }
        Command::Core(CoreCommand::Status(args)) => {
            status_cli::run(
                *args,
                &repo,
                &directory,
                overrides,
                cli.options.no_advice,
                out,
            )?;
        }
        Command::Core(CoreCommand::Diff(_)) => unreachable!("diff handles its own discovery"),
        Command::Core(CoreCommand::MergeBase(args)) => {
            let commits = args
                .commits
                .iter()
                .map(|commit| os_bytes(commit))
                .collect::<Result<Vec<_>>>()?;
            let limits = GraphLimits::default();
            let bases = if args.is_ancestor {
                let [ancestor, descendant] = commits.as_slice() else {
                    return Err("merge-base --is-ancestor takes exactly two commits".into());
                };
                let found = repo.is_ancestor_with_generation_fallback(
                    ancestor,
                    descendant,
                    limits,
                    |error| {
                        diagnostic!("warning: {error}; using object history");
                        Ok(())
                    },
                )?;
                return Ok(u8::from(!found));
            } else if args.octopus {
                repo.octopus_merge_bases(&commits, limits)?
            } else if args.independent {
                repo.independent_commits(&commits, limits)?
            } else if args.fork_point {
                let (reference, commit) = match commits.as_slice() {
                    [reference] => (*reference, BStr::new(b"HEAD")),
                    [reference, commit] => (*reference, *commit),
                    _ => return Err("merge-base --fork-point takes <ref> [<commit>]".into()),
                };
                repo.fork_point(reference, commit, limits)?
                    .into_iter()
                    .collect()
            } else {
                let [first, others @ ..] = commits.as_slice() else {
                    return Err("merge-base needs at least two commits".into());
                };
                if others.is_empty() {
                    return Err("merge-base needs at least two commits".into());
                }
                if !args.all && others.len() == 1 {
                    repo.merge_base(first, others[0], limits)?
                        .into_iter()
                        .collect()
                } else {
                    repo.merge_bases_many(first, others, limits)?
                }
            };
            if bases.is_empty() {
                return Ok(1);
            }
            let every = args.all || args.independent;
            for id in bases.into_iter().take(if every { usize::MAX } else { 1 }) {
                writeln!(out, "{id}")?;
            }
        }
    }
    out.flush()?;
    Ok(0)
}

fn integration_request(repo: &Repository, messages: &[OsString]) -> Result<CommitRequest> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let parts = messages
        .iter()
        .map(|part| os_bytes(part).map(AsRef::as_ref))
        .collect::<Result<Vec<&[u8]>>>()?;
    Ok(CommitRequest {
        message: stripspace(&parts.join(b"\n\n".as_slice())),
        author: identity(repo, "AUTHOR", now)?,
        committer: identity(repo, "COMMITTER", now)?,
        allow_empty: false,
    })
}

fn implicit_committer_with_stack(
    repo: &Repository,
    now: i64,
    settings: &[rgit_core::store::config_stack::Setting],
) -> Result<Signature> {
    let lookup = |field: &str, key: &str, default: &[u8]| -> Result<Vec<u8>> {
        match rgit_core::environment::var_os(format!("GIT_COMMITTER_{field}")) {
            Some(value) => Ok(os_bytes(&value)?.to_vec()),
            None => Ok(settings
                .iter()
                .rev()
                .find(|setting| {
                    rgit_core::store::config_stack::matches_key(&setting.entry, key.as_bytes())
                        .unwrap_or(false)
                })
                .map(|setting| setting.entry.value.clone().unwrap_or_default())
                .or_else(|| repo.config_bytes(key))
                .unwrap_or_else(|| default.to_vec())),
        }
    };
    let name = lookup("NAME", "user.name", b"rgit")?;
    let email = lookup("EMAIL", "user.email", b"rgit@localhost")?;
    identity_from_values("COMMITTER", now, Some(name), Some(email))
}

fn merge_request(
    repo: &Repository,
    settings: &[rgit_core::store::config_stack::Setting],
    messages: &[OsString],
) -> Result<(
    rgit_core::write::MergeRequest,
    Option<Box<dyn std::error::Error>>,
)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let parts = messages
        .iter()
        .map(|part| os_bytes(part).map(AsRef::as_ref))
        .collect::<Result<Vec<&[u8]>>>()?;
    let author = identity_with_stack(repo, "AUTHOR", now, settings);
    let committer = identity_with_stack(repo, "COMMITTER", now, settings);
    let (commit, identity_error) = match (author, committer) {
        (Ok(author), Ok(committer)) => (
            Some(rgit_core::write::CommitIdentity { author, committer }),
            None,
        ),
        (Err(error), _) | (Ok(_), Err(error)) => (None, Some(error)),
    };
    let reflog_committer = match &commit {
        Some(ident) => Some(ident.committer.clone()),
        None => implicit_committer_with_stack(repo, now, settings).ok(),
    };
    Ok((
        rgit_core::write::MergeRequest {
            message: stripspace(&parts.join(b"\n\n".as_slice())),
            commit,
            reflog_committer,
            allow_empty: false,
        },
        identity_error,
    ))
}

fn run_replay(
    out: &mut impl Write,
    repo: &Repository,
    kind: HistoryKind,
    args: ReplayArgs,
    directory: &Path,
    overrides: &[OsString],
) -> Result<u8> {
    if args.quit {
        repo.quit_replay(kind)?;
        return Ok(0);
    }
    if args.ff && kind == HistoryKind::Revert {
        diagnostic!("error: unknown option `ff'");
        return Ok(129);
    }
    if kind == HistoryKind::Revert && (args.record_origin || args.allow_empty) {
        return Err("revert does not support -x or --allow-empty".into());
    }
    let mut mode = None;
    if let Some(empty) = &args.empty {
        // C Git's revert has no --empty, and an unknown value is a usage
        // error.
        if kind == HistoryKind::Revert {
            diagnostic!("error: unknown option `empty'");
            return Ok(129);
        }
        let recovery = &args.recovery;
        if let Some(action) = [
            (recovery.resume, "continue"),
            (recovery.skip, "skip"),
            (recovery.abort, "abort"),
        ]
        .into_iter()
        .find_map(|(set, name)| set.then_some(name))
        {
            return Err(format!("cherry-pick: --empty cannot be used with --{action}").into());
        }
        mode = Some(match empty.as_encoded_bytes() {
            b"drop" => EmptyMode::Drop,
            b"keep" => EmptyMode::Keep,
            b"stop" => EmptyMode::Stop,
            other => {
                diagnostic!(
                    "error: invalid value for '--empty': '{}'",
                    String::from_utf8_lossy(other)
                );
                return Ok(129);
            }
        });
    }
    let request = integration_request(repo, &[])?;
    let settings = external_git::settings(directory, Some(repo), overrides)?;
    let launcher = external_git::GpgLauncher {
        repo,
        settings: &settings,
    };
    let signing = if args.no_commit || args.recovery.abort {
        rgit_core::signing::Signing::Off
    } else {
        signing_cli::configured(args.signing.mode()?, &launcher, b"commit", false)?
    };
    let result = if let Some(action) = args.recovery.action() {
        repo.recover_history_signed(kind, action, &request, None, None, signing)?
    } else {
        let revisions = args
            .revisions
            .iter()
            .map(|name| os_bytes(name).map(AsRef::as_ref))
            .collect::<Result<Vec<&[u8]>>>()?;
        let options = rgit_core::write::ReplayOptions {
            fast_forward: args.ff,
            record_origin: args.record_origin,
            signoff: args.signoff,
            allow_empty: args.allow_empty,
            mainline: args.mainline,
            no_commit: args.no_commit,
            strategy: args.strategy.parse()?,
            empty: mode,
        };
        match repo.replay_signed(kind, &revisions, &request, options, signing) {
            Err(rgit_core::Error::Other(error))
                if error
                    .downcast_ref::<rgit_core::write::MainlineError>()
                    .is_some() =>
            {
                diagnostic!("error: {error}");
                diagnostic!(
                    "fatal: {} failed",
                    if kind == HistoryKind::Revert {
                        "revert"
                    } else {
                        "cherry-pick"
                    }
                );
                return Ok(128);
            }
            result => result?,
        }
    };
    print_history(
        out,
        result,
        if kind == HistoryKind::Revert {
            "revert"
        } else {
            "cherry-pick"
        },
    )
}

fn print_history(out: &mut impl Write, outcome: HistoryOutcome, command: &str) -> Result<u8> {
    let code = match outcome {
        HistoryOutcome::StoppedEmpty if command == "revert" => {
            writeln!(out, "nothing to commit, working tree clean")?;
            1
        }
        HistoryOutcome::StoppedEmpty => {
            diagnostic!(
                "The previous cherry-pick is now empty, possibly due to conflict resolution.\n\
                 If you wish to commit it anyway, use:\n\n    \
                 git commit --allow-empty\n\n\
                 Otherwise, please use 'git {command} --skip'"
            );
            1
        }
        HistoryOutcome::Complete => 0,
        HistoryOutcome::Paused => {
            writeln!(out, "Rebase paused. Run rgit rebase --continue when ready.")?;
            0
        }
        HistoryOutcome::UpToDate => {
            writeln!(out, "Already up to date.")?;
            0
        }
        HistoryOutcome::Conflicted(paths) => {
            for path in paths {
                out.write_all(b"CONFLICT ")?;
                write_entry_path(out, &path, false, false)?;
                writeln!(out)?;
            }
            1
        }
    };
    out.flush()?;
    Ok(code)
}

const COMMIT_HOOKS: [rgit_core::write::Hook; 5] = {
    use rgit_core::write::Hook;
    [
        Hook::PreCommit,
        Hook::PrepareCommitMsg,
        Hook::CommitMsg,
        Hook::PostCommit,
        Hook::PostRewrite,
    ]
};

const MERGE_HOOKS: [rgit_core::write::Hook; 6] = {
    use rgit_core::write::Hook;
    [
        Hook::PreMergeCommit,
        Hook::PreCommit,
        Hook::PrepareCommitMsg,
        Hook::CommitMsg,
        Hook::PostCommit,
        Hook::PostMerge,
    ]
};

fn run_local(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<u8>> {
    fn bytes(value: &Option<OsString>) -> Result<Option<&BStr>> {
        value.as_deref().map(os_bytes).transpose()
    }
    match command {
        Command::Core(CoreCommand::Branch(args)) => {
            let mut sink = io::sink();
            let mut output: &mut dyn Write = if args.quiet && !args.args.lists_branches() {
                &mut sink
            } else {
                out
            };
            return ergonomics_cli::branch(&args.args, directory, overrides, &mut output, err)
                .map(Some);
        }
        Command::Workflow(WorkflowCommand::Checkout(checkout)) => {
            let args = &checkout.args;
            let repo = Repository::discover_history(directory)?;
            repo.work_dir()
                .ok_or("this operation must be run in a work tree")?;
            let paths = args.read_paths(directory)?;
            if args.empty_path_file(&paths) {
                return Ok(Some(0));
            }
            if args.patch() {
                if args.operands().len() > 1 {
                    return Err("only one tree expected".into());
                }
                let tree = args
                    .operands()
                    .first()
                    .map(|arg| os_bytes(arg))
                    .transpose()?;
                let (source, target) = match tree {
                    Some(tree) => (
                        rgit_core::DiffSource::TreeToWorktree(tree),
                        rgit_core::write::ApplyTarget::Both,
                    ),
                    None => (
                        rgit_core::DiffSource::IndexToWorktree,
                        rgit_core::write::ApplyTarget::Worktree,
                    ),
                };
                patch_cli::interactive(&repo, directory, args.paths(), source, target, true, out)?;
                return Ok(Some(0));
            }
            let hook = CheckoutHook::new(&repo, directory, overrides)?;
            let branch = if checkout.quiet {
                struct Restore(bool);
                impl Drop for Restore {
                    fn drop(&mut self) {
                        QUIET_CHECKOUT.set(self.0);
                    }
                }
                let _restore = Restore(QUIET_CHECKOUT.replace(true));
                ergonomics_cli::checkout(args, directory, &repo, &paths, &mut io::sink())?
            } else {
                ergonomics_cli::checkout(args, directory, &repo, &paths, out)?
            };
            return hook.finish(&repo, branch).map(Some);
        }
        Command::Core(CoreCommand::Switch(args)) => {
            let SwitchArgs {
                quiet,
                selection,
                recursion,
                force_create,
                ignore_other_worktrees,
                merge,
                create,
                detach,
                orphan,
                discard_changes,
                target,
            } = args.as_ref();
            let repo = LocalRepository::discover_ergonomics(directory)?;
            let target = bytes(target)?.map(AsRef::as_ref);
            let mut options = selection.options(*discard_changes, *merge, true);
            options.ignore_other_worktrees = *ignore_other_worktrees;
            options.recurse_submodules = recursion.recurse_submodules;
            options.quiet = *quiet;
            let inferred;
            let request = if let Some(branch) = bytes(orphan)? {
                if target.is_some() {
                    diagnostic!("fatal: '--orphan' cannot take <start-point>");
                    return Ok(Some(128));
                }
                SwitchTarget::OrphanEmpty(branch)
            } else if let Some(branch) = bytes(create)? {
                SwitchTarget::New {
                    name: branch,
                    start: target.unwrap_or(b"HEAD"),
                }
            } else if let Some(name) = bytes(force_create)? {
                SwitchTarget::Reset {
                    name,
                    start: target.unwrap_or(b"HEAD"),
                }
            } else if matches!(
                options.track,
                rgit_core::write::CheckoutTracking::Direct
                    | rgit_core::write::CheckoutTracking::Inherit
            ) {
                let start = target.ok_or("--track requires a start point")?;
                inferred = repo.tracking_branch_name(start)?;
                SwitchTarget::New {
                    name: &inferred,
                    start,
                }
            } else if *detach {
                SwitchTarget::Detached(target.unwrap_or(b"HEAD"))
            } else {
                SwitchTarget::Existing(target.ok_or("switch requires a branch name")?)
            };
            let discovered = Repository::discover_history(directory)?;
            let hook = CheckoutHook::new(&discovered, directory, overrides)?;
            let outcome = repo.switch_requested(request, options)?;
            if let rgit_core::write::Switched::Done { clean } = outcome
                && !quiet
            {
                if let Some(branch) = orphan {
                    diagnostic!("Switched to a new branch '{}'", branch.to_string_lossy());
                } else if !discard_changes && !clean {
                    write_carried_changes(&discovered, out)?;
                }
            }
            return hook.finish(&discovered, true).map(Some);
        }
        Command::Core(CoreCommand::Reset(args)) => {
            let (revision, paths) = reset_arguments(args, directory)?;
            let patch = args.patch && !args.no_patch.no_patch;
            let raw = args
                .file
                .read(directory, paths, patch.then_some("--patch"))?;
            if !patch && !raw.is_empty() {
                let mode = if args.soft {
                    Some("soft")
                } else if args.hard {
                    Some("hard")
                } else if args.merge {
                    Some("merge")
                } else if args.keep {
                    Some("keep")
                } else {
                    None
                };
                if let Some(mode) = mode {
                    return Err(format!("Cannot do {mode} reset with paths.").into());
                }
                let repo = Repository::discover_history(directory)?;
                let paths = pathspec_arguments(&repo, &worktree_prefix(&repo, directory)?, &raw)?;
                LocalRepository::discover_ergonomics(directory)?.reset_paths_with_intent(
                    &paths,
                    os_bytes(revision)?,
                    args.intent_to_add,
                )?;
                if !args.quiet {
                    let changes = repo.diff_entries(false)?;
                    if !changes.is_empty() {
                        writeln!(out, "Unstaged changes after reset:")?;
                    }
                    for change in changes {
                        out.write_all(&[change.code, b'\t'])?;
                        write_entry_path(out, &change.path, false, false)?;
                    }
                }
                return Ok(Some(0));
            }
            if patch {
                let repo = Repository::discover_history(directory)?;
                let source = if revision == "HEAD" {
                    rgit_core::DiffSource::HeadToIndex
                } else {
                    rgit_core::DiffSource::TreeToIndex(os_bytes(revision)?)
                };
                patch_cli::interactive(
                    &repo,
                    directory,
                    &raw,
                    source,
                    rgit_core::write::ApplyTarget::Index,
                    true,
                    out,
                )?;
                return Ok(Some(0));
            }
            let ResetArgs {
                soft, hard, keep, ..
            } = args.as_ref();
            let repo = LocalRepository::discover_ergonomics(directory)?;
            let mode = if *soft {
                ResetMode::Soft
            } else if *hard {
                ResetMode::Hard
            } else if *keep {
                ResetMode::Keep
            } else if args.merge {
                ResetMode::Merge
            } else if args.intent_to_add {
                ResetMode::MixedIntent
            } else {
                ResetMode::Mixed
            };
            repo.reset_with_recursion(
                mode,
                os_bytes(revision)?,
                args.recursion.recurse_submodules,
            )?;
            if *hard && !args.quiet {
                let repo = Repository::discover_history(directory)?;
                let head = repo.hook_head()?;
                if !head.is_null() {
                    let raw = repo
                        .object_data(BStr::new(&head.to_string()), rgit_core::ObjectKind::Commit)?;
                    let commit = rgit_core::log_show::Commit::parse(&raw, repo.object_hash())?;
                    write!(out, "HEAD is now at {} ", repo.abbreviate(head)?)?;
                    out.write_all(&rgit_core::log_show::commit_subject(commit.message))?;
                    writeln!(out)?;
                }
            }
        }
        _ => return Ok(None),
    }
    out.flush()?;
    Ok(Some(0))
}

/// A separator forces the first operand to be a revision. Without one,
/// an existing tracked path can begin the path list.
fn reset_arguments<'a>(
    args: &'a ResetArgs,
    directory: &Path,
) -> Result<(&'a std::ffi::OsStr, &'a [OsString])> {
    let head = std::ffi::OsStr::new("HEAD");
    let Some((first, rest)) = args.operands.split_first() else {
        return Ok((head, &args.paths));
    };
    if !args.paths.is_empty() {
        if !rest.is_empty() {
            return Err("expected one revision before --".into());
        }
        return Ok((first, &args.paths));
    }
    if first != "HEAD"
        && !args.soft
        && !args.hard
        && !args.keep
        && !args.merge
        && args.file.pathspec_from_file.is_none()
    {
        let repo = Repository::discover_history(directory)?;
        if let Err(error) = repo.resolve(os_bytes(first)?) {
            let prefix = worktree_prefix(&repo, directory)?;
            let specs = pathspec_arguments(&repo, &prefix, std::slice::from_ref(first))?;
            if !repo.matches_index_path(&specs)? {
                return Err(error.into());
            }
            return Ok((head, &args.operands));
        }
    }
    Ok((first, rest))
}

fn write_carried_changes(repo: &Repository, out: &mut impl Write) -> Result<()> {
    // Include tracked submodules and avoid a scan of untracked files.
    let report = repo.status_report(rgit_core::StatusOptions {
        untracked: rgit_core::UntrackedMode::None,
        ..Default::default()
    })?;
    for change in report.tracked {
        let status = if change.stages.is_some() {
            b'U'
        } else if change.entry.index == b'A' && change.entry.worktree == b'D' {
            continue;
        } else if change.entry.index == b'A' || change.entry.worktree == b' ' {
            change.entry.index
        } else {
            change.entry.worktree
        };
        out.write_all(&[status, b'\t'])?;
        write_entry_path(out, &change.entry.path, false, false)?;
    }
    Ok(())
}

struct CheckoutHook {
    hooks: external_git::Hooks,
    old: rgit_core::ObjectId,
}

impl CheckoutHook {
    fn new(repo: &Repository, directory: &Path, overrides: &[OsString]) -> Result<Self> {
        Ok(Self {
            hooks: external_git::Hooks::new(
                repo,
                directory,
                overrides,
                &[rgit_core::write::Hook::PostCheckout],
            )?,
            old: repo.hook_head()?,
        })
    }

    fn finish(self, repo: &Repository, branch: bool) -> Result<u8> {
        use rgit_core::write::{Hook, HookCall, HookRunner};
        if !self.hooks.enabled(Hook::PostCheckout) {
            return Ok(0);
        }
        let current =
            Repository::discover_history(repo.work_dir().unwrap_or(repo.git_dir()))?.hook_head()?;
        let old = self.old.to_string();
        let new = current.to_string();
        Ok(self.hooks.run(
            Hook::PostCheckout,
            HookCall::new(&[
                old.as_bytes(),
                new.as_bytes(),
                if branch { b"1" } else { b"0" },
            ]),
        )?)
    }
}

/// The `-C` directory relative to the worktree root, as `/`-separated bytes.
fn worktree_prefix(repo: &Repository, directory: &Path) -> Result<Vec<u8>> {
    let root = repo
        .work_dir()
        .ok_or("this operation must be run in a work tree")?
        .canonicalize()?;
    // On Windows the CLI simplifies -C, while receive-pack passes the
    // transport's verbatim worktree path. Compare native canonical paths
    // so aliases and the verbatim prefix agree on both sides.
    #[cfg(windows)]
    let directory = directory.canonicalize()?;
    if !directory.starts_with(&root) && rgit_core::store::discover::Selection::explicit_work_tree()
    {
        // Git treats pathspecs as relative to an explicitly named checkout
        // when it is outside the command's working directory.
        return Ok(Vec::new());
    }
    let relative = directory
        .strip_prefix(&root)
        .map_err(|_| "the -C directory is outside the work tree")?;
    let mut prefix = Vec::new();
    for component in relative.components() {
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(os_bytes(component.as_os_str())?);
    }
    Ok(prefix)
}

// A CLI invocation resolves these once, after alias expansion. Never change
// the process environment to pass defaults to pathspec consumers.
thread_local! {
    static PATH_FLAGS: std::cell::Cell<rgit_core::pathspec::Defaults> = std::cell::Cell::default();
    static QUOTE_HIGH: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn configure_quoting(settings: &[rgit_core::store::config_stack::Setting]) -> Result<()> {
    if let Some(value) = external_git::setting(settings, b"core", None, b"quotepath") {
        QUOTE_HIGH.set(value.entry.boolean()?);
    }
    Ok(())
}

fn pathspec_defaults() -> Result<rgit_core::pathspec::Defaults> {
    let flag = |name: &str| -> Result<bool> {
        let Some(value) = rgit_core::environment::var_os(name) else {
            return Ok(false);
        };
        let value = value.to_string_lossy().to_ascii_lowercase();
        match value.as_str() {
            "" | "0" | "false" | "no" | "off" => Ok(false),
            "1" | "true" | "yes" | "on" => Ok(true),
            other => other.parse::<i64>().map(|number| number != 0).map_err(|_| {
                format!("bad boolean environment value '{value}' for '{name}'").into()
            }),
        }
    };
    let flags = PATH_FLAGS.get();
    let defaults = rgit_core::pathspec::Defaults {
        literal: flags.literal || flag("GIT_LITERAL_PATHSPECS")?,
        glob: flags.glob || flag("GIT_GLOB_PATHSPECS")?,
        noglob: flags.noglob || flag("GIT_NOGLOB_PATHSPECS")?,
        icase: flags.icase || flag("GIT_ICASE_PATHSPECS")?,
    };
    defaults.validate()?;
    Ok(defaults)
}

/// Parse one pathspec argument relative to the `-C` prefix, with C Git's
/// refusal wording.
fn parse_pathspec(
    repo: &Repository,
    prefix: &[u8],
    raw: &BStr,
    defaults: &rgit_core::pathspec::Defaults,
) -> Result<rgit_core::pathspec::Pathspec> {
    if raw.is_empty() {
        return Err("empty path is not a valid pathspec".into());
    }
    if raw.starts_with(b"/") {
        return Err(format!("unsupported pathspec: {raw:?}").into());
    }
    rgit_core::pathspec::Pathspec::parse(raw, prefix, defaults).map_err(|error| {
        if error.outside {
            let root = repo.work_dir().map_or_else(
                || format!("{}/.", repo.git_dir().display()),
                |root| root.display().to_string(),
            );
            format!("{raw}: '{raw}' is outside repository at '{root}'").into()
        } else {
            error.into()
        }
    })
}

/// Resolve pathspec arguments (globs and `:(magic)`) into the canonical
/// top-relative items repository operations accept. Literal paths keep their
/// joined spelling. With only exclude items, the whole tree is the implicit
/// include, as for C Git's `status`, `diff`, `log`, `add`, `restore`,
/// `checkout` and `stash`.
pub(crate) fn pathspec_arguments(
    repo: &Repository,
    prefix: &[u8],
    paths: &[OsString],
) -> Result<Vec<Vec<u8>>> {
    resolve_pathspecs(repo, prefix, paths, false)
}

/// Like [`pathspec_arguments`], but an exclude-only list includes just the
/// current directory, as for C Git's `ls-files`, `grep` and `rm`.
pub(crate) fn cwd_pathspec_arguments(
    repo: &Repository,
    prefix: &[u8],
    paths: &[OsString],
) -> Result<Vec<Vec<u8>>> {
    resolve_pathspecs(repo, prefix, paths, true)
}

fn resolve_pathspecs(
    repo: &Repository,
    prefix: &[u8],
    paths: &[OsString],
    prefer_cwd: bool,
) -> Result<Vec<Vec<u8>>> {
    let defaults = pathspec_defaults()?;
    let mut result = Vec::with_capacity(paths.len() + 1);
    let mut includes = false;
    for path in paths {
        let spec = parse_pathspec(repo, prefix, os_bytes(path)?, &defaults)?;
        includes |= !spec.magic.exclude;
        result.push(spec.canonical());
    }
    if !result.is_empty() && !includes {
        result.push(if prefix.is_empty() || !prefer_cwd {
            b".".to_vec()
        } else {
            prefix.to_vec()
        });
    }
    Ok(result)
}

/// `ls-tree` accepts only literal pathspecs, `top` and `literal` magic.
pub(crate) fn literal_pathspec_arguments(
    repo: &Repository,
    prefix: &[u8],
    paths: &[OsString],
) -> Result<Vec<Vec<u8>>> {
    let defaults = pathspec_defaults()?;
    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        let raw = os_bytes(path)?;
        if !raw.starts_with(b":") && !defaults.glob && !defaults.icase {
            result.push(repo_relative(prefix, raw)?);
            continue;
        }
        let spec = parse_pathspec(repo, prefix, raw, &defaults)?;
        if let Some((name, mnemonic)) = spec.magic_names().first() {
            let mnemonic = mnemonic
                .map(|mnemonic| format!(" (mnemonic: '{mnemonic}')"))
                .unwrap_or_default();
            return Err(format!(
                "{raw}: pathspec magic not supported by this command: '{name}'{mnemonic}"
            )
            .into());
        }
        result.push(if spec.pattern.is_empty() {
            b".".to_vec()
        } else {
            spec.pattern
        });
    }
    Ok(result)
}

/// Lexically join a command-line path onto the prefix without touching the
/// filesystem; `..` may not leave the worktree. `.` for the root is kept.
fn repo_relative(prefix: &[u8], path: &BStr) -> Result<Vec<u8>> {
    if path.is_empty() {
        return Err("empty path is not a valid pathspec".into());
    }
    if path.starts_with(b"/") || path.starts_with(b":") {
        return Err(format!("unsupported pathspec: {path:?}").into());
    }
    if path.ends_with(b"/") && path.iter().any(|&byte| byte != b'/' && byte != b'.') {
        // A trailing slash names a directory; the caller verifies it is one.
        let end = path
            .iter()
            .rposition(|&byte| byte != b'/')
            .map_or(0, |end| end + 1);
        let mut joined = repo_relative(prefix, BStr::new(&path[..end]))?;
        joined.push(b'/');
        return Ok(joined);
    }
    let mut parts: Vec<&[u8]> = prefix
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    let separators: &[u8] = if cfg!(windows) { b"/\\" } else { b"/" };
    for part in path.split(|byte| separators.contains(byte)) {
        match part {
            b"" | b"." => {}
            b".." => {
                parts
                    .pop()
                    .ok_or_else(|| format!("{path:?} is outside the repository"))?;
            }
            part => parts.push(part),
        }
    }
    Ok(if parts.is_empty() {
        b".".to_vec()
    } else {
        parts.join(&b'/')
    })
}

/// Identity from `GIT_<ROLE>_{NAME,EMAIL,DATE}`, else repository-local
/// `user.name`/`user.email`; the timestamp defaults to now in UTC.
fn identity(repo: &Repository, role: &str, now: i64) -> Result<Signature> {
    identity_with_stack(repo, role, now, &[])
}

fn identity_with_stack(
    repo: &Repository,
    role: &str,
    now: i64,
    settings: &[rgit_core::store::config_stack::Setting],
) -> Result<Signature> {
    let lookup = |field: &str, key: &str| -> Result<Option<Vec<u8>>> {
        match rgit_core::environment::var_os(format!("GIT_{role}_{field}")) {
            Some(value) => Ok(Some(os_bytes(&value)?.to_vec())),
            None => Ok(settings
                .iter()
                .rev()
                .find(|setting| {
                    rgit_core::store::config_stack::matches_key(&setting.entry, key.as_bytes())
                        .unwrap_or(false)
                })
                .map(|setting| setting.entry.value.clone().unwrap_or_default())
                .or_else(|| repo.config_bytes(key))),
        }
    };
    let name = lookup("NAME", "user.name")?;
    let email = lookup("EMAIL", "user.email")?;
    identity_from_values(role, now, name, email)
}

fn identity_from_values(
    role: &str,
    now: i64,
    name: Option<Vec<u8>>,
    email: Option<Vec<u8>>,
) -> Result<Signature> {
    let (Some(name), Some(email)) = (
        name.map(|v| without_crud(&v)),
        email.map(|v| without_crud(&v)),
    ) else {
        return Err(format!(
            "{} identity unknown: set user.name and user.email in the repository config",
            role.to_ascii_lowercase()
        )
        .into());
    };
    if name.is_empty() {
        return Err("empty ident name not allowed".into());
    }
    let (seconds, offset_minutes) = match rgit_core::environment::var(format!("GIT_{role}_DATE")) {
        Ok(date) => parse_date(&date).ok_or_else(|| format!("invalid date format: {date}"))?,
        Err(std::env::VarError::NotPresent) => (now, 0),
        Err(error) => return Err(error.into()),
    };
    Ok(Signature {
        name,
        email,
        seconds,
        offset_minutes,
    })
}

/// C Git's `strbuf_addstr_without_crud`: drop leading and trailing bytes
/// that are control/space or `,:;<>"'\\` (current C Git keeps `.`), and
/// remove `<`, `>` and newlines
/// inside, so an identity cannot break the header line.
fn without_crud(value: &[u8]) -> Vec<u8> {
    let crud = |byte: &u8| *byte <= 32 || b",:;<>\"\\'".contains(byte);
    let start = value.iter().position(|b| !crud(b)).unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !crud(b))
        .map_or(start, |end| end + 1);
    value[start..end]
        .iter()
        .copied()
        .filter(|byte| !matches!(byte, b'<' | b'>' | b'\n'))
        .collect()
}

/// C Git's `strbuf_stripspace` without comment removal: strip trailing
/// whitespace from each line, drop leading and trailing blank lines, collapse
/// runs of blank lines, and end every line with a newline.
fn stripspace(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pending_blank = false;
    for line in text.split(|&byte| byte == b'\n') {
        let end = line
            .iter()
            .rposition(|byte| !byte.is_ascii_whitespace())
            .map_or(0, |end| end + 1);
        if end == 0 {
            pending_blank = !out.is_empty();
            continue;
        }
        if pending_blank {
            out.push(b'\n');
            pending_blank = false;
        }
        out.extend_from_slice(&line[..end]);
        out.push(b'\n');
    }
    out
}

fn edited_message(text: &[u8]) -> Vec<u8> {
    let text = text
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| !line.starts_with(b"#"))
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    stripspace(&text)
}

fn write_path(out: &mut impl Write, path: &Path) -> Result<()> {
    let path = dunce::canonicalize(path)?;
    out.write_all(&git_path_bytes(&path)?)?;
    writeln!(out)?;
    Ok(())
}

/// Render an already computed filesystem path using Git's output separators.
fn git_path_bytes(path: &Path) -> Result<Cow<'_, [u8]>> {
    let bytes: &[u8] = os_bytes(path.as_os_str())?.as_ref();
    #[cfg(windows)]
    if bytes.contains(&b'\\') {
        return Ok(Cow::Owned(
            bytes
                .iter()
                .map(|&byte| if byte == b'\\' { b'/' } else { byte })
                .collect(),
        ));
    }
    Ok(Cow::Borrowed(bytes))
}

fn line_ending_warning(path: &[u8], reason: &str) {
    diagnostic!(
        "warning: in the working copy of '{}', {reason} the next time Git touches it",
        BStr::new(path)
    );
}

fn rename_threshold(spec: &str) -> Result<u8> {
    let invalid = || format!("invalid rename threshold '{spec}'");
    if let Some(percent) = spec.strip_suffix('%') {
        let value = percent.parse::<f64>().map_err(|_| invalid())?;
        if (0.0..=100.0).contains(&value) {
            return Ok(value.ceil() as u8);
        }
    } else if !spec.is_empty() && spec.bytes().all(|byte| byte.is_ascii_digit()) {
        let mut digits = spec.bytes().chain(std::iter::repeat(b'0'));
        let tens = digits.next().ok_or_else(invalid)? - b'0';
        let units = digits.next().ok_or_else(invalid)? - b'0';
        return Ok(tens * 10
            + units
            + u8::from(spec.as_bytes().iter().skip(2).any(|&byte| byte != b'0')));
    }
    Err(invalid().into())
}

fn write_config_origin(out: &mut impl Write, label: &[u8]) -> Result<()> {
    let mut quoted = Vec::new();
    write_entry_path(&mut quoted, label, false, false)?;
    out.write_all(quoted.strip_suffix(b"\n").unwrap_or(&quoted))?;
    Ok(())
}

fn write_entry_path(out: &mut impl Write, path: &[u8], nul: bool, quote_space: bool) -> Result<()> {
    write_quoted_path(out, path, nul, quote_space)?;
    out.write_all(&[if nul { 0 } else { b'\n' }])?;
    Ok(())
}

fn write_quoted_path(
    out: &mut impl Write,
    path: &[u8],
    nul: bool,
    quote_space: bool,
) -> io::Result<()> {
    if nul {
        out.write_all(path)?;
        return Ok(());
    }
    let quote_high = QUOTE_HIGH.get();
    let quote = path.iter().any(|&byte| {
        byte < 32
            || byte == 127
            || (quote_high && byte >= 128)
            || byte == b'"'
            || byte == b'\\'
            || (quote_space && byte == b' ')
    });
    if !quote {
        return out.write_all(path);
    }
    out.write_all(b"\"")?;
    for &byte in path {
        match byte {
            b'\n' => out.write_all(b"\\n")?,
            b'\r' => out.write_all(b"\\r")?,
            b'\t' => out.write_all(b"\\t")?,
            7 => out.write_all(b"\\a")?,
            8 => out.write_all(b"\\b")?,
            11 => out.write_all(b"\\v")?,
            12 => out.write_all(b"\\f")?,
            b'"' | b'\\' => {
                out.write_all(b"\\")?;
                out.write_all(&[byte])?;
            }
            128..=255 if !quote_high => out.write_all(&[byte])?,
            0..=31 | 127..=255 => write!(out, "\\{byte:03o}")?,
            _ => out.write_all(&[byte])?,
        }
    }
    if quote {
        out.write_all(b"\"")?;
    }
    Ok(())
}

#[derive(Args, Default)]
#[group(skip)]
struct PathspecFile {
    /// Read one pathspec per line from a file or standard input (-).
    #[arg(long, value_name = "file")]
    pathspec_from_file: Option<OsString>,
    #[arg(long)]
    pathspec_file_nul: bool,
}

impl PathspecFile {
    fn read<'a>(
        &self,
        directory: &Path,
        paths: &'a [OsString],
        conflict: Option<&str>,
    ) -> Result<std::borrow::Cow<'a, [OsString]>> {
        let Some(file) = &self.pathspec_from_file else {
            if self.pathspec_file_nul {
                return Err(
                    "the option '--pathspec-file-nul' requires '--pathspec-from-file'".into(),
                );
            }
            return Ok(paths.into());
        };
        if let Some(flag) = conflict {
            return Err(format!(
                "options '--pathspec-from-file' and '{flag}' cannot be used together"
            )
            .into());
        }
        if !paths.is_empty() {
            return Err(
                "'--pathspec-from-file' and pathspec arguments cannot be used together".into(),
            );
        }
        Ok(pathspec_file(directory, file, self.pathspec_file_nul)?.into())
    }
}

/// Pathspecs read from `file` (relative to `directory`, or `-` for standard
/// input) as C Git's `--pathspec-from-file` does: one per line, a trailing
/// carriage return dropped and a leading `"` decoded as a C-style quoted
/// name; or, with `nul`, NUL-separated names taken verbatim.
fn pathspec_file(directory: &Path, file: &std::ffi::OsStr, nul: bool) -> Result<Vec<OsString>> {
    use std::io::Read as _;

    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    if file == "-" {
        crate::runner::stdin()
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
    } else {
        std::fs::File::open(directory.join(file))
            .map_err(|error| {
                format!(
                    "could not open '{}' for reading: {error}",
                    file.to_string_lossy()
                )
            })?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes.len() as u64 > LIMIT {
        return Err("pathspec file exceeds byte limit".into());
    }
    let separator = if nul { 0 } else { b'\n' };
    let body = bytes.strip_suffix(&[separator]).unwrap_or(&bytes);
    let mut specs = Vec::new();
    if bytes.is_empty() {
        return Ok(specs);
    }
    for record in body.split(|&byte| byte == separator) {
        let spec = if nul {
            record.to_vec()
        } else {
            let line = record.strip_suffix(b"\r").unwrap_or(record);
            if line.starts_with(b"\"") {
                match rgit_core::plumbing::quoted_path(line) {
                    Ok((decoded, [])) => decoded,
                    _ => {
                        return Err(format!("line is badly quoted: {}", BStr::new(line)).into());
                    }
                }
            } else {
                line.to_vec()
            }
        };
        if spec.is_empty() {
            return Err("empty string is not a valid pathspec. please use . instead if you meant to match all paths".into());
        }
        specs.push(native_path(&spec)?.into_os_string());
    }
    Ok(specs)
}

#[cfg(unix)]
fn native_path(bytes: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn native_path(bytes: &[u8]) -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::str::from_utf8(bytes).map_err(|_| "path is not valid UTF-8")?,
    ))
}

#[cfg(unix)]
fn os_bytes(value: &std::ffi::OsStr) -> Result<&BStr> {
    use std::os::unix::ffi::OsStrExt;
    Ok(BStr::new(value.as_bytes()))
}

#[cfg(not(unix))]
fn os_bytes(value: &std::ffi::OsStr) -> Result<&BStr> {
    // Refuse unrepresentable paths rather than silently replacing code units.
    Ok(BStr::new(
        value
            .to_str()
            .ok_or("path or revision is not valid UTF-8")?,
    ))
}

fn run_transport(
    command: &Command,
    dir: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let code = match command {
        Command::Transport(TransportCommand::Backfill(args)) => {
            let repo = Repository::discover_history(dir)?;
            let revision = args
                .revision
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .unwrap_or_else(|| BStr::new(b"HEAD"));
            repo.backfill(
                revision,
                args.sparse.no_sparse && !args.sparse.sparse,
                &transport_options(dir, Some(overrides))?,
            )?;
            0
        }
        Command::Transport(TransportCommand::LsRemote(args)) => {
            let repo = match transport::TransportRepository::discover(dir) {
                Ok(repo) => Some(repo),
                Err(transport::Error::Store(error))
                    if matches!(*error, rgit_core::store::Error::NotRepository(_)) =>
                {
                    None
                }
                Err(error) => return Err(error.into()),
            };
            return ls_remote(args, repo.as_ref(), dir, overrides, out).map(Some);
        }
        Command::Transport(TransportCommand::Clone(args)) => {
            if args.extra._no_tags || args.extra._object_format.is_some() {
                return Err("clone --no-tags and --object-format are unsupported".into());
            }
            let CloneArgs {
                source,
                server,
                cut,
                behavior:
                    CloneBehaviorArgs {
                        bare,
                        mirror,
                        no_checkout,
                        sparse,
                        no_sparse,
                        no_hardlinks,
                        depth,
                        single_branch,
                        no_single_branch,
                        local,
                        no_local,
                    },
                selection:
                    CloneSelectionArgs {
                        quiet,
                        verbose,
                        branch,
                        filter,
                        bundle_uri,
                        ref_format,
                        remote,
                        target,
                    },
                submodules:
                    CloneSubmoduleArgs {
                        recurse_submodules,
                        shallow_submodules,
                        remote_submodules,
                        ..
                    },
                references,
                extra,
            } = args.as_ref();
            let CloneReferenceArgs {
                reference,
                reference_if_able,
                dissociate,
            } = references.as_ref();
            let quiet = quiet.is_quiet();
            let _verbose = verbose.is_verbose();
            let sparse = *sparse && !*no_sparse;
            let bare = (*bare && !extra.no_bare) || (*mirror && !extra.no_mirror);
            if *recurse_submodules && (bare || *no_checkout) {
                return Err("--recurse-submodules requires a checked-out worktree".into());
            }
            let exclude = cut.exclude()?;
            let references: Vec<_> = reference
                .iter()
                .map(|path| (path, true))
                .chain(reference_if_able.iter().map(|path| (path, false)))
                .map(|(path, required)| transport::CloneReference {
                    path: path.as_path(),
                    required,
                })
                .collect();
            let raw = os_bytes(remote)?;
            let target = dir.join(match target {
                Some(path) => path.clone(),
                None => PathBuf::from(transport::clone_name_at(dir, raw, bare)?),
            });
            transport::clone_with_mode(
                raw,
                &target,
                CloneOptions {
                    bare,
                    checkout: !*no_checkout,
                    no_hardlinks: *no_hardlinks,
                    depth: *depth,
                    cut: transport::ShallowCut {
                        since: cut.since()?,
                        exclude: &exclude,
                    },
                    single_branch: *single_branch,
                    filter: filter
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    bundle_uri: bundle_uri.as_deref(),
                    ref_format: (*ref_format).into(),
                    references: &references,
                    dissociate: *dissociate,
                    branch: branch
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                },
                transport::CloneMode {
                    shared: source.shared,
                    sparse,
                    origin: source
                        .origin
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    revision: source
                        .revision
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    config: &source.config,
                    reject_shallow: (server.reject_shallow || server.no_reject_shallow)
                        .then_some(server.reject_shallow),
                    mirror: *mirror,
                    local: (*local || *no_local).then_some(*local),
                    single_branch: no_single_branch.then_some(false),
                },
                &ServerOptions::apply_values(
                    transport_options(dir, Some(overrides))?,
                    server.upload_pack.as_deref(),
                    &server.server_options,
                )?,
            )?;
            if *recurse_submodules {
                let repo = Repository::discover_queries(&target)?;
                let request = integration_request(&repo, &[]).ok();
                for row in repo.submodule_clone_recursive(
                    rgit_core::write::SubmoduleUpdate {
                        remote: *remote_submodules,
                        depth: if *shallow_submodules {
                            NonZeroU32::new(1)
                        } else {
                            None
                        },
                        request: request.as_ref(),
                        ..Default::default()
                    },
                    &transport_options(&target, Some(overrides))?,
                )? {
                    if quiet {
                        continue;
                    }
                    out.write_all(b"Submodule path '")?;
                    out.write_all(&row.path)?;
                    writeln!(out, "': checked out '{}'", row.id)?;
                }
            }
            0
        }
        Command::Transport(TransportCommand::Fetch(args)) => {
            if args.extra._prune_tags {
                return Err("fetch --prune-tags is unsupported".into());
            }
            let FetchPolicyArgs {
                atomic,
                no_prune_tags: _,
                progress: _,
                refmap,
                stdin,
                all,
                multiple,
                append,
                keep: _,
                set_upstream,
                porcelain,
                no_porcelain: _,
                dry_run,
                force,
            } = &args.policy;
            let FetchUpdateArgs {
                refspecs,
                recursion,
                remote,
                prune,
                no_prune: _,
                tags,
                no_tags,
                write_fetch_head: _,
                depth,
                server,
                cut,
                unshallow,
                deepen,
                update_shallow,
                filter,
                no_write_fetch_head,
                quiet,
                verbose,
            } = &args.updates;
            let quiet = quiet.is_quiet();
            let _verbose = verbose.level();
            let repo = transport::TransportRepository::discover(dir)?;
            let exclude = cut.exclude()?;
            let mut options = server.apply(transport_options(dir, Some(overrides))?)?;
            options.recurse_submodules = recursion.recurse_submodules;
            options.reflog_action = reflog_action("fetch");
            options.set_upstream = *set_upstream;
            let mut input = Vec::new();
            let mut refspecs = refspecs
                .iter()
                .map(|arg| os_bytes(arg).map(AsRef::as_ref))
                .collect::<Result<Vec<&[u8]>>>()?;
            if *stdin {
                use std::io::Read;
                const LIMIT: u64 = 16 * 1024 * 1024;
                crate::runner::stdin()
                    .take(LIMIT + 1)
                    .read_to_end(&mut input)?;
                if input.len() as u64 > LIMIT || input.contains(&0) {
                    return Err("invalid or excessive fetch refspec input".into());
                }
                refspecs.extend(
                    input
                        .split(|b| *b == b'\n')
                        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                        .filter(|line| !line.is_empty()),
                );
                if refspecs.is_empty() {
                    return Err("empty fetch refspec input".into());
                }
            }
            if refmap.as_ref().is_some_and(|value| !value.is_empty()) {
                return Err("non-empty fetch --refmap is unsupported".into());
            }
            options.explicit_tracking_only = refmap.is_some();
            options.atomic_fetch = *atomic;
            if *atomic && (*all || *multiple || *set_upstream || options.recurse_submodules) {
                return Err(
                    "atomic fetch requires a single remote without recursion or upstream changes"
                        .into(),
                );
            }
            use transport::FetchSelection;
            let remote: Option<&[u8]> = remote
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref);
            let mut names = Vec::new();
            let selected;
            let all = *all && !args.extra.no_all;
            let force = *force && !args.extra.no_force;
            let selection = if all {
                if remote.is_some() {
                    return Err("fetch --all does not take a repository argument".into());
                }
                FetchSelection::All
            } else if *multiple {
                names.extend(remote);
                names.extend_from_slice(&refspecs);
                FetchSelection::Multiple(&names)
            } else {
                selected = match remote {
                    Some(name) => name.to_vec(),
                    None => repo.default_remote(&options)?,
                };
                FetchSelection::Single(&selected)
            };
            let fetch = FetchOptions {
                append: *append,
                refspecs: if *multiple { &[] } else { &refspecs },
                force,
                prune: *prune,
                tags: *tags,
                no_tags: *no_tags,
                depth: *depth,
                cut: transport::ShallowCut {
                    since: cut.since()?,
                    exclude: &exclude,
                },
                unshallow: *unshallow,
                deepen: deepen.and_then(NonZeroU32::new),
                update_shallow: *update_shallow,
                filter: filter
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                no_write_fetch_head: *no_write_fetch_head,
                dry_run: *dry_run,
            };
            fetch_selected(&repo, selection, fetch, &options, *porcelain, quiet, out)?
        }
        Command::Daily(daily::DailyCommand::Remote(args)) => match &args.command {
            Some(daily::RemoteCommand::Prune { name, dry_run }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let options = transport_options(dir, Some(overrides))?;
                let remote = os_bytes(name)?;
                let names = transport::prune_with_preview(&repo, remote, &options, *dry_run)?;
                if !names.is_empty() {
                    write_transport_line(out, b"Pruning ", remote, b"")?;
                    write_transport_line(
                        out,
                        b"URL: ",
                        &transport::remote_url(Some(&repo), remote, &options)?,
                        b"",
                    )?;
                }
                for name in names {
                    let prefix: &[u8] = if *dry_run {
                        b" * [would prune] "
                    } else {
                        b" * [pruned] "
                    };
                    write_transport_line(
                        out,
                        prefix,
                        name.strip_prefix(b"refs/remotes/").unwrap_or(&name),
                        b"",
                    )?;
                }
                0
            }
            Some(daily::RemoteCommand::Show { no_query, names }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let options = transport_options(dir, Some(overrides))?;
                if names.is_empty() {
                    for name in transport::remote_names(&repo) {
                        out.write_all(&name)?;
                        out.write_all(b"\n")?;
                    }
                }
                for name in names {
                    let show =
                        transport::remote_show(&repo, os_bytes(name)?, !*no_query, &options)?;
                    print_remote_show(out, &show)?;
                }
                0
            }
            Some(daily::RemoteCommand::SetHead {
                auto,
                delete,
                name,
                branch,
            }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let options = transport_options(dir, Some(overrides))?;
                let name = os_bytes(name)?;
                let action = if *auto {
                    transport::SetHead::Auto
                } else if *delete {
                    transport::SetHead::Delete
                } else {
                    transport::SetHead::Branch(
                        branch
                            .as_deref()
                            .map(os_bytes)
                            .transpose()?
                            .ok_or("missing branch")?,
                    )
                };
                match transport::set_remote_head(&repo, name, action, &options) {
                    Ok(outcome) => {
                        if *auto && let Some(current) = &outcome.current {
                            let (name, current) = (name.escape_ascii(), current.escape_ascii());
                            match &outcome.previous {
                                None => writeln!(
                                    out,
                                    "'{name}/HEAD' is now created and points to '{current}'"
                                )?,
                                Some(previous) if Some(previous) == outcome.current.as_ref() => {
                                    writeln!(
                                        out,
                                        "'{name}/HEAD' is unchanged and points to '{current}'"
                                    )?
                                }
                                Some(previous) => writeln!(
                                    out,
                                    "'{name}/HEAD' has changed from '{}' and now points to '{current}'",
                                    previous.escape_ascii()
                                )?,
                            }
                        }
                        0
                    }
                    Err(transport::Error::Repository(error)) if matches!(error.as_ref(), rgit_core::Error::Other(inner) if inner.is::<transport::SetHeadError>()) =>
                    {
                        diagnostic!("error: {error}");
                        1
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Some(daily::RemoteCommand::Update { prune, names }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let options = transport_options(dir, Some(overrides))?;
                let names = names
                    .iter()
                    .map(|name| os_bytes(name).map(AsRef::as_ref))
                    .collect::<Result<Vec<_>>>()?;
                let selection = if names.is_empty() {
                    transport::FetchSelection::UpdateDefault
                } else {
                    transport::FetchSelection::Multiple(&names)
                };
                fetch_selected(
                    &repo,
                    selection,
                    FetchOptions {
                        prune: *prune,
                        ..Default::default()
                    },
                    &options,
                    false,
                    false,
                    out,
                )?
            }
            _ => return Ok(None),
        },
        Command::Transport(TransportCommand::Pull(args)) => {
            return run_pull(args, dir, overrides, out).map(Some);
        }
        Command::Transport(TransportCommand::UpdateServerInfo { force }) => {
            transport::update_server_info(&transport::TransportRepository::discover(dir)?, *force)?;
            0
        }
        Command::Transport(
            kind @ (TransportCommand::Push(args) | TransportCommand::SendPack(args)),
        ) => {
            let send_pack = matches!(kind, TransportCommand::SendPack(_));
            let PushPolicyArgs {
                progress,
                quiet,
                verbose,
                set_upstream,
                stdin,
                all,
                mirror,
                force_if_includes,
                no_force_if_includes,
                signed,
                no_signed,
                recurse_submodules,
                no_recurse_submodules: _,
                receive_pack,
                push_options,
            } = &args.policy;
            let quiet = quiet.is_quiet();
            let verbose = verbose.is_verbose();
            let PushUpdateArgs {
                remote,
                refspecs,
                no_verify,
                force,
                force_with_lease,
                dry_run,
                porcelain,
                delete,
                tags,
                atomic,
            } = &args.updates;
            let repo = transport::TransportRepository::discover(dir)?;
            if send_pack && (*mirror || *set_upstream) {
                return Err("send-pack does not support --mirror or --set-upstream".into());
            }
            if *all && (*delete || *tags || !refspecs.is_empty()) {
                return Err("--all/--branches conflicts with --delete, --tags and refspecs".into());
            }
            if *delete && (remote.is_none() || refspecs.is_empty()) {
                return Err("push --delete requires a remote and at least one ref".into());
            }
            if send_pack && remote.is_none() {
                return Err("send-pack requires a repository".into());
            }
            if *stdin && !send_pack {
                return Err("--stdin requires send-pack".into());
            }
            let mut input = Vec::new();
            if *stdin {
                use std::io::Read;
                const LIMIT: u64 = 16 * 1024 * 1024;
                crate::runner::stdin()
                    .take(LIMIT + 1)
                    .read_to_end(&mut input)?;
                if input.len() as u64 > LIMIT || input.contains(&0) {
                    return Err("invalid or excessive refspec input".into());
                }
            }
            let lines = input
                .split(|&b| b == b'\n')
                .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                .filter(|l| !l.is_empty());
            let arguments = refspecs.iter().map(|arg| os_bytes(arg).map(AsRef::as_ref));
            let mut mappings = Vec::with_capacity(refspecs.len());
            for raw in arguments.chain(lines.map(Ok)) {
                let raw: &[u8] = raw?;
                if mappings.len() >= 65536 {
                    return Err("too many refspecs".into());
                }
                // `+<src>:<dst>` forces this destination alone.
                let (force, raw) = match raw.strip_prefix(b"+") {
                    Some(rest) if !*delete => (true, rest),
                    _ => (false, raw),
                };
                let mut fields = raw.splitn(2, |byte| *byte == b':');
                let first = fields.next().unwrap_or_default();
                let second = fields.next();
                let (source, destination) = if *delete {
                    if second.is_some() {
                        return Err("push --delete accepts ref names".into());
                    }
                    (b"".as_slice(), first)
                } else {
                    (first, second.unwrap_or(first))
                };
                mappings.push(PushRef {
                    source,
                    destination,
                    force,
                });
            }
            let mut leases = Vec::new();
            for lease in force_with_lease {
                let value = os_bytes(lease)?;
                if value.is_empty() {
                    leases.push(Lease::Tracking);
                } else {
                    let mut fields = value.splitn(2, |&byte| byte == b':');
                    let name = fields.next().unwrap_or_default();
                    leases.push(Lease::Ref {
                        name,
                        expected: fields.next(),
                    });
                }
            }
            let mut options = transport_options(dir, Some(overrides))?;
            options.receive_pack = receive_pack
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(|b| b.to_vec());
            options.server_options = push_options
                .iter()
                .map(|option| os_bytes(option).map(|bytes| bytes.to_vec()))
                .collect::<Result<_>>()?;
            options.skip_pre_push = *no_verify || send_pack;
            options.pre_push = (!options.skip_pre_push).then(|| {
                Box::new(external_git::PrePush {
                    directory: dir.to_owned(),
                    overrides: overrides.to_vec(),
                }) as Box<dyn transport::PrePush>
            });
            let remote = remote
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref);
            let group = match remote {
                Some(name) if !send_pack => transport::push_group(&repo, name, &options)?,
                _ => Vec::new(),
            };
            if group.len() > 1 && *atomic {
                return Err("--atomic requires a single remote".into());
            }
            let push = PushOptions {
                mirror: *mirror,
                set_upstream: *set_upstream,
                all: *all,
                send_pack,
                force_if_includes: (*force_if_includes || *no_force_if_includes)
                    .then_some(*force_if_includes),
                signed: if *no_signed {
                    Some("false")
                } else {
                    signed.as_deref()
                },
                recurse: match recurse_submodules.as_deref() {
                    Some("check") => transport::PushSubmodules::Check,
                    Some("on-demand") => transport::PushSubmodules::OnDemand,
                    _ => transport::PushSubmodules::No,
                },
                force: *force,
                tags: *tags,
                leases: &leases,
                atomic: *atomic,
                dry_run: *dry_run,
                porcelain: *porcelain,
            };
            let mut failed = false;
            let targets = group
                .iter()
                .map(|name| Some(name.as_slice()))
                .chain(group.is_empty().then_some(remote));
            for target in targets {
                let mut result =
                    match transport::push_with(&repo, target, &mappings, push, &options) {
                        Ok(result) => result,
                        Err(error) if !group.is_empty() => {
                            diagnostic!(
                                "error: could not push to {}: {error}",
                                String::from_utf8_lossy(target.unwrap_or_default())
                            );
                            failed = true;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    };
                let additional = std::mem::take(&mut result.additional);
                for result in std::iter::once(result).chain(additional) {
                    if *porcelain {
                        failed |= write_push_porcelain(out, &result)?;
                    } else {
                        if verbose && !quiet && !result.url.is_empty() {
                            write_transport_line(out, b"Pushing to ", &result.url, b"")?;
                        }
                        for (name, status) in result.refs {
                            match status {
                                PushStatus::Accepted | PushStatus::UpToDate if quiet => {}
                                PushStatus::Accepted | PushStatus::UpToDate if *progress => {
                                    write_transport_line(
                                        &mut crate::runner::Stderr,
                                        b"ok ",
                                        &name,
                                        b"",
                                    )?
                                }
                                PushStatus::UpToDate => {
                                    write_transport_line(out, b"up to date ", &name, b"")?
                                }
                                PushStatus::Accepted => {
                                    write_transport_line(out, b"ok ", &name, b"")?
                                }
                                PushStatus::Rejected(reason) => {
                                    failed = true;
                                    write_transport_line(out, b"rejected ", &name, &reason)?;
                                }
                                PushStatus::Unacknowledged => {
                                    failed = true;
                                    write_transport_line(out, b"unacknowledged ", &name, b"")?;
                                }
                            }
                        }
                        if !quiet {
                            write_tag_differences(out, &result.tags)?;
                        }
                    }
                    if let Some(error) = result.tracking_error {
                        failed = true;
                        diagnostic!(
                            "error: remote status received, but local tracking update failed: {error}"
                        );
                    }
                }
            }
            u8::from(failed)
        }
        _ => return Ok(None),
    };
    out.flush()?;
    Ok(Some(code))
}

fn write_push_porcelain(out: &mut impl Write, result: &transport::PushOutcome) -> io::Result<bool> {
    let mut failed = false;
    if !result.reports.is_empty() {
        out.write_all(b"To ")?;
        out.write_all(&result.url)?;
        writeln!(out)?;
    }
    for report in &result.reports {
        let (flag, summary): (u8, Vec<u8>) = match &result.refs[&report.destination] {
            PushStatus::UpToDate => (b'=', b"[up to date]".to_vec()),
            PushStatus::Accepted => match (&report.old, &report.new) {
                (Some(old), Some(new)) if report.forced => {
                    (b'+', format!("{old}...{new} (forced update)").into_bytes())
                }
                (Some(old), Some(new)) => (b' ', format!("{old}..{new}").into_bytes()),
                _ if report.source.is_empty() => (b'-', b"[deleted]".to_vec()),
                _ if report.destination.starts_with(b"refs/tags/") => (b'*', b"[new tag]".to_vec()),
                _ => (b'*', b"[new branch]".to_vec()),
            },
            PushStatus::Rejected(reason) => {
                failed = true;
                let label = if report.remote_rejection {
                    b"[remote rejected]".as_slice()
                } else {
                    b"[rejected]"
                };
                let reason = match reason.as_slice() {
                    b"tag already exists" => b"already exists".as_slice(),
                    b"fetch first (remote tip is unavailable)" => b"fetch first",
                    other => other,
                };
                (b'!', [label, b" (", reason, b")"].concat())
            }
            PushStatus::Unacknowledged => {
                failed = true;
                (
                    b'!',
                    b"[remote failure] (remote failed to report status)".to_vec(),
                )
            }
        };
        out.write_all(&[flag, b'\t'])?;
        out.write_all(&report.source)?;
        out.write_all(b":")?;
        out.write_all(&report.destination)?;
        out.write_all(b"\t")?;
        out.write_all(&summary)?;
        writeln!(out)?;
    }
    writeln!(out, "Done")?;
    Ok(failed)
}

fn ls_remote(
    args: &LsRemoteArgs,
    repo: Option<&transport::TransportRepository>,
    dir: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let options = args
        .server
        .apply(transport_options(dir, Some(overrides))?)?;
    let selected;
    let remote: &[u8] = match (&args.remote, repo) {
        (Some(name), _) => os_bytes(name)?.as_ref(),
        (None, Some(repo)) => {
            selected = repo.default_remote(&options)?;
            &selected
        }
        (None, None) => b"origin",
    };
    if args.get_url {
        out.write_all(&transport::remote_url(repo, remote, &options)?)?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(0);
    }
    let refs = transport::ls_remote(repo, remote, &options)?;
    if args.remote.is_none() && !args.quiet {
        let url = transport::remote_url(repo, remote, &options)?;
        let mut stderr = crate::runner::Stderr;
        stderr.write_all(b"From ")?;
        stderr.write_all(&url)?;
        stderr.write_all(b"\n")?;
    }
    let keys = args
        .sort
        .iter()
        .map(|key| {
            let (reverse, field) = match key.strip_prefix('-') {
                Some(field) => (true, field),
                None => (false, key.as_str()),
            };
            let field = match field {
                "refname" => LsRemoteSort::Name,
                "version:refname" | "v:refname" => LsRemoteSort::Version,
                "objectname" => LsRemoteSort::Object,
                _ => return Err(format!("unknown field name: {field}").into()),
            };
            Ok((field, reverse))
        })
        .collect::<Result<Vec<_>>>()?;
    let patterns = args
        .patterns
        .iter()
        .map(|pattern| os_bytes(pattern).map(|bytes| bytes.to_vec()))
        .collect::<Result<Vec<_>>>()?;
    struct Row {
        name: Vec<u8>,
        id: rgit_core::ObjectId,
        symref: Option<Vec<u8>>,
    }
    let mut rows = Vec::new();
    for reference in refs.refs {
        let name = reference.name;
        let pseudo = !name.starts_with(b"refs/");
        let kind_ok = (!args.heads && !args.tags)
            || (args.heads && name.starts_with(b"refs/heads/"))
            || (args.tags && name.starts_with(b"refs/tags/"));
        if !kind_ok || (args.refs && pseudo) {
            continue;
        }
        let matches = |name: &[u8]| {
            patterns.is_empty()
                || patterns
                    .iter()
                    .any(|pattern| transport::ref_pattern_matches(pattern, name))
        };
        if matches(&name)
            && let Some(id) = reference.id
        {
            rows.push(Row {
                name: name.clone(),
                id,
                symref: reference.symref_target.filter(|_| args.symref),
            });
        }
        if let Some(peeled) = reference.peeled.filter(|_| !args.refs) {
            let name = [name.as_slice(), b"^{}"].concat();
            if matches(&name) {
                rows.push(Row {
                    name,
                    id: peeled,
                    symref: None,
                });
            }
        }
    }
    for (field, reverse) in keys {
        rows.sort_by(|left, right| {
            let order = match field {
                LsRemoteSort::Name => left.name.cmp(&right.name),
                LsRemoteSort::Version => version_cmp(&left.name, &right.name),
                LsRemoteSort::Object => left.id.cmp(&right.id),
            };
            if reverse { order.reverse() } else { order }
        });
    }
    for row in &rows {
        if let Some(target) = &row.symref {
            out.write_all(b"ref: ")?;
            out.write_all(target)?;
            out.write_all(b"\t")?;
            out.write_all(&row.name)?;
            out.write_all(b"\n")?;
        }
        write!(out, "{}\t", row.id)?;
        out.write_all(&row.name)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(if args.exit_code && rows.is_empty() {
        2
    } else {
        0
    })
}

#[derive(Clone, Copy)]
enum LsRemoteSort {
    Name,
    Version,
    Object,
}

/// Version ordering of names: runs of decimal digits compare numerically.
fn version_cmp(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut a, mut b) = (left, right);
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let run = |bytes: &[u8]| bytes.iter().take_while(|b| b.is_ascii_digit()).count();
                let (na, nb) = (run(a), run(b));
                let trim = |digits: &[u8]| {
                    let zeros = digits.iter().take_while(|&&b| b == b'0').count();
                    digits[zeros..].to_vec()
                };
                let (da, db) = (trim(&a[..na]), trim(&b[..nb]));
                let order = da.len().cmp(&db.len()).then_with(|| da.cmp(&db));
                if order != Ordering::Equal {
                    return order;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn print_remote_show(out: &mut impl Write, show: &transport::RemoteShow) -> Result<()> {
    use transport::{BranchState, PushState, RemoteHead};
    let plural = |count: usize, one: &str, many: &str| {
        if count == 1 {
            one.to_owned()
        } else {
            many.to_owned()
        }
    };
    out.write_all(b"* remote ")?;
    out.write_all(&show.name)?;
    out.write_all(b"\n")?;
    for url in &show.fetch_urls {
        out.write_all(b"  Fetch URL: ")?;
        out.write_all(url)?;
        out.write_all(b"\n")?;
    }
    for url in &show.push_urls {
        out.write_all(b"  Push  URL: ")?;
        out.write_all(url)?;
        out.write_all(b"\n")?;
    }
    match &show.head {
        RemoteHead::NotQueried => out.write_all(b"  HEAD branch: (not queried)\n")?,
        RemoteHead::Unknown => out.write_all(b"  HEAD branch: (unknown)\n")?,
        RemoteHead::Branch(branch) => {
            out.write_all(b"  HEAD branch: ")?;
            out.write_all(branch)?;
            out.write_all(b"\n")?;
        }
    }
    let queried = !matches!(show.head, RemoteHead::NotQueried);
    if !show.branches.is_empty() {
        let heading = plural(show.branches.len(), "Remote branch:", "Remote branches:");
        if queried {
            writeln!(out, "  {heading}")?;
        } else {
            writeln!(out, "  {heading} (status not queried)")?;
        }
        let width = show
            .branches
            .iter()
            .map(|(name, _)| name.len())
            .max()
            .unwrap_or(0);
        for (name, state) in &show.branches {
            out.write_all(b"    ")?;
            out.write_all(name)?;
            let status = match state {
                BranchState::NotQueried => {
                    out.write_all(b"\n")?;
                    continue;
                }
                BranchState::Tracked => "tracked".to_owned(),
                BranchState::New => format!(
                    "new (next fetch will store in remotes/{})",
                    show.name.escape_ascii()
                ),
                BranchState::Stale => "stale (use 'git remote prune' to remove)".to_owned(),
            };
            out.write_all(&vec![b' '; width - name.len() + 1])?;
            writeln!(out, "{status}")?;
        }
    }
    if !show.pulls.is_empty() {
        writeln!(
            out,
            "  {}",
            plural(
                show.pulls.len(),
                "Local branch configured for 'git pull':",
                "Local branches configured for 'git pull':"
            )
        )?;
        let width = show
            .pulls
            .iter()
            .map(|line| line.local.len())
            .max()
            .unwrap_or(0);
        // Git right-aligns "merges" under "rebases" when both appear.
        let rebases = show.pulls.iter().any(|line| line.rebase);
        for line in &show.pulls {
            out.write_all(b"    ")?;
            out.write_all(&line.local)?;
            out.write_all(&vec![b' '; width - line.local.len() + 1])?;
            out.write_all(if line.rebase {
                b"rebases onto remote "
            } else if rebases {
                b" merges with remote "
            } else {
                b"merges with remote "
            })?;
            out.write_all(&line.remote)?;
            out.write_all(b"\n")?;
        }
    }
    match &show.pushes {
        None => {
            out.write_all(b"  Local ref configured for 'git push' (status not queried):\n")?;
            out.write_all(b"    (matching) pushes to (matching)\n")?;
        }
        Some(lines) if lines.is_empty() => {}
        Some(lines) => {
            let heading = plural(
                lines.len(),
                "Local ref configured for 'git push'",
                "Local refs configured for 'git push'",
            );
            if queried {
                writeln!(out, "  {heading}:")?;
            } else {
                writeln!(out, "  {heading} (status not queried):")?;
            }
            let source = lines
                .iter()
                .map(|line| line.source.len())
                .max()
                .unwrap_or(0);
            let target = lines
                .iter()
                .map(|line| line.destination.len())
                .max()
                .unwrap_or(0);
            for line in lines {
                out.write_all(b"    ")?;
                out.write_all(&line.source)?;
                out.write_all(&vec![b' '; source - line.source.len() + 1])?;
                out.write_all(if line.forced {
                    b"forces to "
                } else {
                    b"pushes to "
                })?;
                out.write_all(&line.destination)?;
                if let Some(state) = line.state {
                    out.write_all(&vec![b' '; target - line.destination.len() + 1])?;
                    out.write_all(match state {
                        PushState::UpToDate => b"(up to date)",
                        PushState::FastForwardable => b"(fast-forwardable)",
                        PushState::LocalOutOfDate => b"(local out of date)",
                        PushState::Create => b"(create)",
                    })?;
                }
                out.write_all(b"\n")?;
            }
        }
    }
    Ok(())
}

/// Git's reflog action for a transport command: `GIT_REFLOG_ACTION`, else
/// the subcommand followed by its own arguments (`fetch -q origin`).
fn reflog_action(command: &str) -> Option<Vec<u8>> {
    if let Some(value) = rgit_core::environment::var_os("GIT_REFLOG_ACTION") {
        return Some(value.to_string_lossy().as_bytes().to_vec());
    }
    let args = runner::args();
    let position = args.iter().position(|arg| arg == command)?;
    let mut action = command.as_bytes().to_vec();
    for arg in &args[position + 1..] {
        action.push(b' ');
        action.extend_from_slice(arg.to_string_lossy().as_bytes());
    }
    Some(action)
}

fn run_pull(
    args: &PullArgs,
    dir: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let pol = &args.policy;
    let ft = &args.fetch;
    let mg = &args.merge;
    let quiet = pol.quiet.is_quiet();
    let _verbose = pol.verbose.is_verbose();
    if mg.edit {
        return Err("pull --edit is unsupported".into());
    }
    let integration = Repository::discover_integration(dir)?;
    let repo = transport::TransportRepository::discover(dir)?;
    let settings = external_git::settings(dir, Some(&integration), overrides)?;
    // Only consult a configuration choice when the command line did not
    // already select the policy. A missing policy permits fast-forwards only.
    let explicit = pol.rebase || pol.no_rebase || pol.ff_only || pol.ff || pol.no_ff;
    let rebase = if explicit {
        Some(pol.rebase && !pol.ff_only)
    } else {
        let branch = integration.current_branch()?;
        branch
            .as_deref()
            .and_then(|name| external_git::setting(&settings, b"branch", Some(name), b"rebase"))
            .or_else(|| external_git::setting(&settings, b"pull", None, b"rebase"))
            .map(|s| s.entry.boolean())
            .transpose()?
    };
    let use_rebase = rebase == Some(true);
    let merge_policy = if pol.ff_only {
        rgit_core::write::MergePolicy::FastForwardOnly
    } else if pol.no_ff {
        rgit_core::write::MergePolicy::NoFastForward
    } else if explicit {
        rgit_core::write::MergePolicy::FastForward
    } else if let Some(value) = external_git::setting(&settings, b"pull", None, b"ff") {
        if value
            .entry
            .value
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case(b"only"))
        {
            rgit_core::write::MergePolicy::FastForwardOnly
        } else if value.entry.boolean()? {
            rgit_core::write::MergePolicy::FastForward
        } else {
            rgit_core::write::MergePolicy::NoFastForward
        }
    } else if rebase.is_none() {
        rgit_core::write::MergePolicy::FastForwardOnly
    } else {
        rgit_core::write::MergePolicy::FastForward
    };
    if use_rebase
        && (mg.squash
            || mg.strategy.name.is_some()
            || mg.no_commit
            || mg.allow_unrelated_histories
            || pol.no_ff)
    {
        return Err("merge options are unsupported with pull --rebase".into());
    }

    let no_verify = mg.no_verify && !mg.verify;
    let no_commit = mg.no_commit && !mg.commit;
    let squash = mg.squash && !mg.no_squash;
    let signoff = mg.signoff && !mg.no_signoff;
    let autostash = pol.autostash
        || (!pol.no_autostash
            && external_git::setting(
                &settings,
                if use_rebase { b"rebase" } else { b"merge" },
                None,
                b"autostash",
            )
            .map(|s| s.entry.boolean())
            .transpose()?
            .unwrap_or(false));
    let pull_log = if pol.no_log { Some(0) } else { pol.log };

    let request = if ft.dry_run
        || (merge_policy == rgit_core::write::MergePolicy::FastForwardOnly && !use_rebase)
    {
        let identity = repo.reflog_identity()?;
        let committer = identity_from_values(
            "COMMITTER",
            identity.seconds,
            Some(identity.name),
            Some(identity.email),
        )?;
        CommitRequest {
            message: Vec::new(),
            author: committer.clone(),
            committer,
            allow_empty: false,
        }
    } else {
        integration_request(&integration, &[])?
    };

    let names: &[rgit_core::write::Hook] = if use_rebase {
        &[rgit_core::write::Hook::PostRewrite]
    } else {
        &MERGE_HOOKS
    };
    let runner = external_git::Hooks::new(&integration, dir, overrides, names)?;
    let hooks = runner.any().then_some(rgit_core::write::CommitHooks {
        runner: &runner,
        no_verify,
    });
    let verify = mg.verify_signatures
        || (!mg.no_verify_signatures
            && external_git::setting(&settings, b"merge", None, b"verifysignatures")
                .map(|s| s.entry.boolean())
                .transpose()?
                .unwrap_or(false));
    let launcher = external_git::GpgLauncher {
        repo: &integration,
        settings: &settings,
    };
    let mut verifier = verify
        .then(|| {
            signing_cli::verifier(
                &integration,
                &launcher,
                rgit_core::signing::gpg::Trust::Marginal,
            )
        })
        .transpose()?;

    let old_head = integration.resolve(BStr::new(b"HEAD")).ok();

    let mut options = transport_options(dir, Some(overrides))?;
    options.pull_log = pull_log;
    options.set_upstream = pol.set_upstream;
    options.recurse_submodules = pol.recursion.recurse_submodules;
    options.reflog_action = reflog_action("pull");
    let policy = if merge_policy == rgit_core::write::MergePolicy::FastForwardOnly {
        PullPolicy::FastForwardOnly
    } else if use_rebase {
        PullPolicy::Rebase
    } else {
        PullPolicy::Merge
    };
    let mut trailers = Vec::new();
    if signoff && policy == PullPolicy::Rebase {
        let who = &request.committer;
        trailers.push(
            [
                b"Signed-off-by: ".as_slice(),
                &who.name,
                b" <",
                &who.email,
                b">",
            ]
            .concat(),
        );
    }
    let result = transport::pull_with_settings(
        &repo,
        args.remote
            .as_deref()
            .map(os_bytes)
            .transpose()?
            .map(AsRef::as_ref),
        args.branch
            .as_deref()
            .map(os_bytes)
            .transpose()?
            .map(AsRef::as_ref),
        transport::PullSettings {
            policy,
            fetch: FetchOptions {
                append: ft.append,
                force: ft.force,
                prune: ft.prune && !ft.no_prune,
                tags: ft.tags && !ft.no_tags,
                no_tags: ft.no_tags && !ft.tags,
                depth: ft.depth,
                deepen: ft.deepen.and_then(NonZeroU32::new),
                unshallow: ft.unshallow,
                update_shallow: ft.update_shallow,
                dry_run: ft.dry_run,
                ..Default::default()
            },
            all: ft.all,
            no_ff: merge_policy == rgit_core::write::MergePolicy::NoFastForward,
            autostash,
            trailers,
            merge: rgit_core::write::MergeSettings {
                reflog_action: reflog_action("pull"),
                signoff,
                strategy: mg
                    .strategy
                    .name
                    .as_deref()
                    .map(|name| -> Result<_> {
                        Ok(rgit_core::write::MergeStrategy::parse(os_bytes(name)?)?)
                    })
                    .transpose()?
                    .unwrap_or_default(),
                options: mg.strategy.options.parse()?,
                squash: squash.then(|| b"Squashed pull\n".to_vec()),
                no_commit,
                allow_unrelated_histories: mg.allow_unrelated_histories,
                ..Default::default()
            },
        },
        &request,
        &options,
        transport::PullChecks {
            hooks,
            verifier: verifier.as_mut(),
        },
    )?;
    if ft.dry_run {
        return Ok(0);
    }
    if !quiet
        && mg.stat.choice() == Some(true)
        && let Some(old) = old_head
        && let Ok(new) = integration.resolve(BStr::new(b"HEAD"))
        && old != new
    {
        let filter = rgit_core::diff_options::DiffFilter::default();
        let diff_req = rgit_core::DiffRequest {
            dirstat_changes: false,
            relative: b"",
            pickaxe: Default::default(),
            style: rgit_core::log_show::HistoryDiff::Stat,
            renames: None,
            similarity: Default::default(),
            filter: &filter,
            order: Default::default(),
            content: rgit_core::diff_options::ContentDiff::default(),
            raw: false,
            check: false,
            submodule: rgit_core::submodule::SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Default::default(),
        };
        if let Ok(report) =
            integration.diff_report(rgit_core::DiffSource::TreesById(old, new), &[], &diff_req)
        {
            let _ = pretty::diff(out, &report.diff);
        }
    }
    if quiet && matches!(result, HistoryOutcome::UpToDate | HistoryOutcome::Complete) {
        return Ok(0);
    }
    print_history(out, result, "pull")
}

fn fetch_selected(
    repo: &transport::TransportRepository,
    selection: transport::FetchSelection<'_>,
    mut fetch: transport::FetchOptions<'_>,
    options: &transport::Options,
    porcelain: bool,
    quiet: bool,
    out: &mut impl Write,
) -> Result<u8> {
    fn display(
        out: &mut impl Write,
        result: transport::FetchOutcome,
        porcelain: bool,
        quiet: bool,
    ) -> Result<()> {
        if porcelain {
            for change in result.changes {
                use transport::FetchChangeKind;
                let flag = match change.kind {
                    FetchChangeKind::Created => '*',
                    FetchChangeKind::Pruned => '-',
                    FetchChangeKind::FastForward => ' ',
                    FetchChangeKind::Forced => '+',
                    FetchChangeKind::TagUpdate => 't',
                };
                write!(out, "{flag} {} {} ", change.old, change.new)?;
                out.write_all(&change.name)?;
                writeln!(out)?;
            }
        } else if !quiet {
            print_fetch(out, result)?;
        }
        Ok(())
    }
    match transport::fetch_targets(repo, selection, options)? {
        transport::FetchTargets::Single(name) => {
            display(
                out,
                transport::fetch_with(repo, name, fetch, options)?,
                porcelain,
                quiet,
            )?;
            Ok(0)
        }
        transport::FetchTargets::Batch(names) => {
            if !fetch.refspecs.is_empty() || options.set_upstream {
                return Err("group fetch cannot take refspecs or --set-upstream".into());
            }
            let mut failed = false;
            for name in names {
                if !quiet && !porcelain {
                    write_transport_line(out, b"Fetching ", &name, b"")?;
                }
                match transport::fetch_with(repo, &name, fetch, options) {
                    Ok(result) => {
                        if !quiet && !porcelain {
                            print_fetch(&mut crate::runner::Stderr, result)?;
                        } else {
                            display(out, result, porcelain, quiet)?;
                        }
                        fetch.append = true;
                    }
                    Err(error) => {
                        failed = true;
                        diagnostic!(
                            "error: could not fetch {}: {error}",
                            String::from_utf8_lossy(&name)
                        );
                    }
                }
            }
            Ok(u8::from(failed))
        }
    }
}

fn print_fetch(out: &mut impl Write, result: transport::FetchOutcome) -> Result<()> {
    for name in result.updated {
        write_transport_line(out, b"updated ", &name, b"")?;
    }
    write_tag_differences(out, &result.tags)
}

fn write_transport_line(
    out: &mut impl Write,
    prefix: &[u8],
    name: &[u8],
    reason: &[u8],
) -> Result<()> {
    out.write_all(prefix)?;
    out.write_all(name)?;
    if !reason.is_empty() {
        write!(out, ": {}", reason.escape_ascii())?;
    }
    out.write_all(b"\n")?;
    Ok(())
}

fn write_tag_differences(out: &mut impl Write, tags: &[TagDifference]) -> Result<()> {
    for tag in tags {
        let describe = |id: Option<rgit_core::ObjectId>| {
            id.map_or_else(|| "-".to_owned(), |id| id.to_string())
        };
        write!(out, "tag {} {} ", describe(tag.local), describe(tag.remote))?;
        write_transport_line(out, b"", &tag.name, b"")?;
    }
    Ok(())
}

fn transport_options(directory: &Path, overrides: Option<&[OsString]>) -> Result<Options> {
    fn unicode(key: &str) -> Result<Option<String>> {
        match rgit_core::environment::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    let token = unicode("RGIT_HTTP_BEARER_TOKEN")?;
    let user = unicode("RGIT_HTTP_USERNAME")?;
    let password = unicode("RGIT_HTTP_PASSWORD")?;
    let http_credential = match (token, user, password) {
        (Some(token), None, None) => Some(HttpCredential::Bearer(token)),
        (None, Some(username), Some(password)) => {
            Some(HttpCredential::Basic { username, password })
        }
        (None, None, None) => None,
        _ => return Err("supply a bearer token or both Basic credential fields".into()),
    };
    let ssh_credential = match (
        rgit_core::environment::var_os("RGIT_SSH_KEY"),
        rgit_core::environment::var_os("RGIT_SSH_KNOWN_HOSTS"),
    ) {
        (Some(key), known) => {
            let known_hosts = known
                .map(PathBuf::from)
                .or_else(|| {
                    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                    rgit_core::environment::var_os(home)
                        .map(|path| PathBuf::from(path).join(".ssh").join("known_hosts"))
                })
                .ok_or("SSH known_hosts path is required")?;
            Some(SshCredential {
                identity_file: key.into(),
                known_hosts,
            })
        }
        (None, None) => None,
        (None, Some(_)) => return Err("SSH identity file is required".into()),
    };
    let mut bundle_uri = None;
    for item in overrides.into_iter().flatten() {
        let bytes = item.as_encoded_bytes();
        let Some(equal) = bytes.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let (key, value) = (&bytes[..equal], &bytes[equal + 1..]);
        if key.eq_ignore_ascii_case(b"transfer.bundleuri") {
            bundle_uri = Some(
                if [b"true".as_slice(), b"yes", b"on", b"1"]
                    .iter()
                    .any(|v| value.eq_ignore_ascii_case(v))
                {
                    true
                } else if [b"false".as_slice(), b"no", b"off", b"0", b""]
                    .iter()
                    .any(|v| value.eq_ignore_ascii_case(v))
                {
                    false
                } else {
                    return Err("invalid transfer.bundleURI value".into());
                },
            );
        }
    }
    let ssh_runner = overrides
        .filter(|_| ssh_credential.is_none())
        .map(|_| Box::new(external_ssh::ExternalSsh) as Box<dyn transport::SshRunner>);
    let mut https_roots = Vec::new();
    if let Some(ca) = rgit_core::environment::var_os("RGIT_HTTP_CA_DER") {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join(ca))?
            .take(65537)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > 65536 {
            return Err("invalid HTTPS root certificate length".into());
        }
        https_roots.push(bytes);
    }
    Ok(Options {
        directory: Some(directory.to_owned()),
        bundle_uri,
        http_credential,
        https_roots,
        http_credential_origin: unicode("RGIT_HTTP_CREDENTIAL_ORIGIN")?,
        ssh_credential,
        ssh_runner,
        config_overrides: overrides.map(<[OsString]>::to_vec),
        credential_runner: overrides.map(|_| {
            Box::new(external_git::CredentialLauncher {
                directory: directory.to_owned(),
            }) as Box<dyn transport::CredentialRunner>
        }),
        ..Options::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn parsed_commands_fit_their_size_budgets() {
        for (name, bytes, limit) in [
            ("Cli", size_of::<Cli>(), CLI_SIZE_BUDGET),
            ("Command", size_of::<Command>(), COMMAND_SIZE_BUDGET),
            ("RevList", size_of::<history_cli::RevList>(), 224),
            ("RevList arguments", size_of::<query_cli::RevList>(), 112),
            (
                "MaintenanceCommand",
                size_of::<maintenance::MaintenanceCommand>(),
                24,
            ),
            ("WorkflowCommand", size_of::<WorkflowCommand>(), 16),
            ("TransferCommand", size_of::<TransferCommand>(), 16),
            ("TransportCommand", size_of::<TransportCommand>(), 64),
            ("DailyCommand", size_of::<daily::DailyCommand>(), 64),
            (
                "HistoryCommand",
                size_of::<history_cli::HistoryCommand>(),
                64,
            ),
            (
                "InvestigationCommand",
                size_of::<investigation::InvestigationCommand>(),
                64,
            ),
            (
                "SigningCommand",
                size_of::<signing_cli::SigningCommand>(),
                64,
            ),
            (
                "MetadataCommand",
                size_of::<query_cli::MetadataCommand>(),
                16,
            ),
            (
                "ObjectCommand",
                size_of::<plumbing_cli::ObjectCommand>(),
                16,
            ),
            (
                "PackPlumbing",
                size_of::<pack_plumbing_cli::PackPlumbing>(),
                64,
            ),
            (
                "ListingCommand",
                size_of::<ergonomics_cli::ListingCommand>(),
                64,
            ),
            (
                "TreePlumbingCommand",
                size_of::<tree_plumbing_cli::TreePlumbingCommand>(),
                64,
            ),
            ("WorktreeRoot", size_of::<worktree_cli::WorktreeRoot>(), 64),
            (
                "SparseCheckout",
                size_of::<sparse_cli::SparseCheckout>(),
                64,
            ),
            ("CommitGraph", size_of::<maintenance::CommitGraph>(), 64),
        ] {
            diagnostic!("{name}: {bytes} bytes");
            assert!(bytes <= limit, "{name} is {bytes} bytes, limit is {limit}");
        }
    }

    #[test]
    fn transport_and_plumbing_arguments_parse_on_a_one_mebibyte_stack() -> io::Result<()> {
        check_parser_stack(1024 * 1024)
    }

    #[test]
    fn transport_and_plumbing_arguments_parse_on_a_half_mebibyte_stack() -> io::Result<()> {
        check_parser_stack(512 * 1024)
    }

    #[cfg(not(windows))]
    #[test]
    fn transport_and_plumbing_arguments_parse_on_a_quarter_mebibyte_stack() -> io::Result<()> {
        check_parser_stack(256 * 1024)
    }

    #[inline(never)]
    fn check_query_parser() {
        for args in [
            &["rgit", "diff", "--stat"][..],
            &["rgit", "-C", ".", "diff", "--cached", "--stat"],
            &["rgit", "blame", "--line-porcelain", "HEAD", "--", "a"],
            &["rgit", "rev-list", "--count", "HEAD"],
            &["rgit", "log", "-n", "50", "--oneline"],
            &["rgit", "grep", "-F", "the"],
        ] {
            let argv: Vec<_> = args.iter().map(OsString::from).collect();
            let mut matches = query_matches(&argv).unwrap_or_else(|| panic!("{args:?}"));
            assert!(Cli::from_arg_matches_mut(&mut matches).is_ok(), "{args:?}");
        }
        assert!(query_matches(&["rgit".into(), "diff".into(), "--help".into()]).is_none());
    }

    fn check_parser_stack(bytes: usize) -> io::Result<()> {
        let parser = std::thread::Builder::new()
            .name(format!("cli-parser-{bytes}"))
            .stack_size(bytes);
        let worker = parser.spawn(|| {
            check_query_parser();
            let clone = Cli::try_parse_from(["rgit", "clone", "--depth=2", "./source"]);
            assert!(matches!(
                clone.map(|cli| cli.command),
                Ok(Command::Transport(TransportCommand::Clone(_)))
            ));
            let fetch = Cli::try_parse_from(["rgit", "fetch", "--prune"]);
            assert!(matches!(
                fetch.map(|cli| cli.command),
                Ok(Command::Transport(TransportCommand::Fetch(_)))
            ));
            let push = Cli::try_parse_from(["rgit", "push", "--force-with-lease", "origin"]);
            assert!(matches!(
                push.map(|cli| cli.command),
                Ok(Command::Transport(TransportCommand::Push(_)))
            ));
            // Keep the fixture table off the worker stack as coverage grows.
            const CASES: &[&[&str]] = &[
                &[
                    "rgit",
                    "fetch",
                    "--atomic",
                    "--stdin",
                    "--refmap=",
                    "--no-tags",
                    "origin",
                ],
                &["rgit", "push", "-qu", "--atomic", "origin", "topic"],
                &["rgit", "status", "--porcelain=v2", "-z"],
                &["rgit", "status", "--find-renames=75%", "--ignored=matching"],
                &["rgit", "commit", "-vv", "--cleanup=strip", "-c", "HEAD"],
                &["rgit", "add", "-i", "--", "tracked"],
                &["rgit", "clean", "-id", "-e", "keep"],
                &["rgit", "column", "--mode=row,dense", "--width=48"],
                &["rgit", "rebase", "--no-verify", "trunk"],
                &["rgit", "rebase", "-q", "main", "topic"],
                &["rgit", "refs", "exists", "refs/heads/main"],
                &["rgit", "submodule--helper", "get-default-remote", "lib"],
                &[
                    "rgit",
                    "apply",
                    "--exclude=src/generated/*",
                    "--include",
                    "*.txt",
                    "--unidiff-zero",
                    "--build-fake-ancestor=tmp",
                ],
                &[
                    "rgit",
                    "merge",
                    "--signoff",
                    "--no-signoff",
                    "--no-progress",
                    "topic",
                ],
                &["rgit", "mergetool", "--no-prompt", "file"],
                &["rgit", "backfill", "--no-sparse", "HEAD"],
                &[
                    "rgit",
                    "upload-pack",
                    "--timeout=1",
                    "--advertise-refs",
                    ".",
                ],
                &[
                    "rgit",
                    "prune",
                    "-nv",
                    "--expire=now",
                    "--exclude-promisor-objects",
                ],
                &["rgit", "log", "--show-pulls", "--", "tracked"],
                &["rgit", "describe", "--candidates=2", "--broken"],
                &["rgit", "shortlog", "-sne", "--group=trailer:Review", "HEAD"],
                &["rgit", "receive-pack", "--stateless-rpc", "."],
                &["rgit", "upload-archive", "."],
                &["rgit", "archive", "--remote=file:///tmp/repository", "HEAD"],
                &["rgit", "credential", "fill"],
                &["rgit", "credential-store", "--file=credentials", "get"],
                &["rgit", "credential-cache", "--socket=cache/socket", "exit"],
                &[
                    "rgit",
                    "diff",
                    "--binary",
                    "--histogram",
                    "--find-copies=60%",
                ],
                &[
                    "rgit",
                    "log",
                    "--find-copies-harder",
                    "--break-rewrites=30%/65%",
                ],
                &["rgit", "show", "--find-copies"],
                &[
                    "rgit",
                    "show",
                    "-m",
                    "--stat",
                    "--format=%H",
                    "HEAD",
                    "HEAD^",
                ],
                &["rgit", "notes", "merge", "-s", "cat_sort_uniq", "review"],
                &[
                    "rgit",
                    "--no-replace-objects",
                    "replace",
                    "--graft",
                    "HEAD",
                    "HEAD~",
                ],
                &["rgit", "merge", "first", "second"],
                &["rgit", "merge", "--squash", "-X", "theirs", "first"],
                &["rgit", "merge", "-s", "ours", "first", "second"],
                &["rgit", "rebase", "-X", "ignore-all-space", "base"],
                &["rgit", "cherry-pick", "--strategy-option=ours", "first"],
                &[
                    "rgit",
                    "diff",
                    "--word-diff=porcelain",
                    "--dirstat=lines,cumulative,5",
                    "--summary",
                    "-p",
                ],
                &["rgit", "fmt-merge-msg", "--log=5", "-m", "message"],
                &["rgit", "whatchanged", "--i-still-use-this", "-n", "3"],
                &[
                    "rgit",
                    "show-branch",
                    "--more=2",
                    "--sha1-name",
                    "main",
                    "topic",
                ],
                &["rgit", "request-pull", "-p", "base", "origin", "main"],
                &["rgit", "--no-pager", "log", "--color=always"],
                &["rgit", "rebase", "-i", "--autosquash", "base"],
                &[
                    "rgit",
                    "rebase",
                    "-r",
                    "--signoff",
                    "--autostash",
                    "--no-ff",
                    "base",
                ],
                &["rgit", "history", "split", "HEAD~1", "--", "part"],
                &["rgit", "grep", "-Ewn", "--context=1", "alpha|beta", "HEAD"],
                &[
                    "rgit",
                    "bundle",
                    "create",
                    "--version=3",
                    "backup.bundle",
                    "--all",
                    "--filter=blob:none",
                ],
                &[
                    "rgit",
                    "rev-parse",
                    "--git-path",
                    "index",
                    "--symbolic-full-name",
                    "HEAD",
                ],
                &["rgit", "restore", "-p", "--source=HEAD", "--", "path"],
                &["rgit", "merge", "--verify-signatures", "first", "second"],
                &["rgit", "commit-graph", "verify"],
                &["rgit", "count-objects", "-vH"],
                &["rgit", "verify-pack", "-v", "pack.idx"],
                &["rgit", "index-pack", "--stdin", "--strict"],
                &["rgit", "unpack-objects", "-nq", "--strict"],
                &["rgit", "pack-objects", "--stdout", "--revs", "--all"],
                &[
                    "rgit",
                    "pack-objects",
                    "--stdout",
                    "--revs",
                    "--filter=blob:none",
                    "--delta-base-offset",
                    "--thin",
                ],
                &[
                    "rgit",
                    "clone",
                    "--recurse-submodules",
                    "--reference-if-able=cache",
                    "source",
                ],
                &["rgit", "multi-pack-index", "verify"],
                &["rgit", "index-pack", "--stdin", "-v", "--fix-thin"],
                &["rgit", "unpack-objects", "-r", "-q"],
                &["rgit", "pack-objects", "--stdout", "--revs", "--thin"],
                &[
                    "rgit",
                    "merge-file",
                    "-p",
                    "--zdiff3",
                    "-L",
                    "a",
                    "-L",
                    "b",
                    "-L",
                    "c",
                    "x",
                    "y",
                    "z",
                ],
                &["rgit", "stripspace", "--comment-lines"],
                &["rgit", "update-index", "--unresolve", "path"],
                &["rgit", "checkout", "-m", "--", "path"],
                &["rgit", "checkout", "-q", "main"],
                &["rgit", "branch", "--quiet", "-d", "topic"],
                &["rgit", "merge", "-q", "--ff-only", "topic"],
                &["rgit", "merge", "-q"],
                &["rgit", "stash", "push", "--quiet"],
                &["rgit", "log", "--diff-filter=R", "--oneline"],
                &["rgit", "show", "--diff-filter=d", "--name-status"],
                &["rgit", "diff-tree", "-r", "-M", "--diff-filter=AM", "HEAD"],
                &["rgit", "check-attr", "--cached", "-a", "--", "path"],
                &["rgit", "describe", "--all", "--first-parent", "HEAD"],
                &["rgit", "name-rev", "--tags", "--name-only", "HEAD"],
                &["rgit", "reflog", "expire", "--dry-run", "--all"],
                &["rgit", "interpret-trailers", "--parse"],
                &["rgit", "help", "-a", "--no-aliases"],
                &["rgit", "help", "-g"],
                &["rgit", "help", "status"],
                &[
                    "rgit",
                    "scalar",
                    "clone",
                    "--no-maintenance",
                    "--full-clone",
                    "--no-src",
                    "./source",
                    "enlist",
                ],
                &[
                    "rgit",
                    "scalar",
                    "reconfigure",
                    "-a",
                    "--maintenance=disable",
                ],
                &["rgit", "scalar", "run", "commit-graph"],
                &[
                    "rgit",
                    "url-parse",
                    "-c",
                    "host",
                    "https://example.com/repo.git",
                ],
                &["rgit", "shortlog", "--group=trailer:Acked-by", "HEAD"],
                &["rgit", "check-mailmap", "--stdin"],
                &["rgit", "var", "-l"],
                &["rgit", "archive", "--format=zip", "--prefix=src/", "HEAD"],
                &["rgit", "bundle", "verify", "-q", "source.bundle"],
                &[
                    "rgit",
                    "bundle",
                    "unbundle",
                    "source.bundle",
                    "refs/heads/main",
                ],
                &[
                    "rgit",
                    "submodule",
                    "add",
                    "-b",
                    "main",
                    "--name",
                    "remote",
                    "./remote",
                    "deps/remote",
                ],
                &[
                    "rgit",
                    "submodule",
                    "update",
                    "--init",
                    "--remote",
                    "--recursive",
                    "--",
                    "deps/remote",
                ],
                &[
                    "rgit",
                    "cat-file",
                    "--batch-all-objects",
                    "--unordered",
                    "--batch",
                ],
                &["rgit", "verify-commit", "--raw", "-v", "HEAD"],
                &["rgit", "verify-tag", "v1"],
                &["rgit", "commit", "-S", "-m", "signed"],
                &["rgit", "commit", "-Skey", "-m", "signed"],
                &[
                    "rgit",
                    "commit",
                    "--gpg-sign=key",
                    "--no-gpg-sign",
                    "-m",
                    "unsigned",
                ],
                &["rgit", "tag", "-s", "-m", "signed", "v1"],
                &["rgit", "worktree", "prune", "-nv", "--expire=now"],
                &["rgit", "worktree", "lock", "--reason=backup", "linked"],
                &["rgit", "worktree", "unlock", "linked"],
                &["rgit", "worktree", "move", "-f", "-f", "linked", "new"],
                &["rgit", "worktree", "repair", "new"],
                &["rgit", "log", "--show-signature"],
                &["rgit", "show", "--show-signature"],
                &["rgit", "diff", "--cached", "--name-status", "--", "path"],
                &[
                    "rgit",
                    "diff",
                    "--no-index",
                    "--ignore-blank-lines",
                    "--unified=0",
                    "a",
                    "b",
                ],
                &[
                    "rgit",
                    "log",
                    "--graph",
                    "--pretty=%h%n%s",
                    "--date=iso-strict",
                    "a...b",
                ],
                &["rgit", "show", "--numstat", "--format=%s", "HEAD:dir"],
                &["rgit", "rev-parse", "--path-format=relative", "--git-dir"],
                &["rgit", "log", "--grep=topic", "--follow", "--", "path"],
                &["rgit", "log", "-Sx+", "--pickaxe-regex"],
                &["rgit", "log", "-Gx+"],
                &["rgit", "log", "-L2,+3:path"],
                &[
                    "rgit",
                    "bisect",
                    "start",
                    "--term-old=fast",
                    "--term-new=slow",
                ],
                &["rgit", "bisect", "run", "./test-case", "--verbose"],
                &["rgit", "bisect", "speed/fast", "HEAD"],
                &[
                    "rgit",
                    "bisect",
                    "start",
                    "--no-checkout",
                    "HEAD",
                    "--first-parent",
                    "HEAD~4",
                    "--",
                    "src",
                ],
                &["rgit", "bisect", "replay", "saved.log"],
                &[
                    "rgit",
                    "rev-list",
                    "--objects",
                    "--filter=combine:blob:none+sparse:oid=HEAD%3aspec",
                    "HEAD",
                ],
                &["rgit", "branch", "-f", "topic", "HEAD"],
                &["rgit", "branch", "-vv", "--sort=-refname", "--no-merged"],
                &["rgit", "format-patch", "--base=auto", "--stdout", "HEAD~2"],
                &["rgit", "worktree", "remove", "-f", "-f", "linked"],
                &["rgit", "rev-list", "--author=Name", "--all"],
                &[
                    "rgit",
                    "rev-list",
                    "--exclude=private/*",
                    "--branches=topic/*",
                    "--exclude-hidden=fetch",
                    "--glob=refs/tags/*",
                    "--not",
                    "--remotes",
                    "--stdin",
                    "--objects",
                    "--missing=print-info",
                    "--missing-only",
                ],
                &["rgit", "patch-id", "--stable"],
                &["rgit", "patch-id", "--verbatim"],
                &[
                    "rgit",
                    "log",
                    "--all-match",
                    "--grep=a",
                    "--grep=b",
                    "-Sx",
                    "--pickaxe-all",
                ],
                &["rgit", "cherry", "-v", "main"],
                &["rgit", "commit", "--fixup=HEAD"],
                &["rgit", "rebase", "--autosquash", "base"],
                &["rgit", "merge-index", "unused", "-a"],
                &["rgit", "merge-tree", "--write-tree", "left", "right"],
                &["rgit", "range-diff", "old...new"],
                &["rgit", "write-tree", "--missing-ok"],
                &["rgit", "show-ref", "-d", "--hash", "--abbrev=9", "main"],
                &["rgit", "ls-files", "-oi", "--exclude-standard"],
                &[
                    "rgit",
                    "sparse-checkout",
                    "set",
                    "--sparse-index",
                    "--stdin",
                ],
                &[
                    "rgit",
                    "sparse-checkout",
                    "check-rules",
                    "--no-cone",
                    "-z",
                    "--stdin",
                ],
                &["rgit", "gc", "--auto", "--prune=now", "--keep-largest-pack"],
                &[
                    "rgit",
                    "maintenance",
                    "run",
                    "--auto",
                    "--task=commit-graph",
                ],
                &[
                    "rgit",
                    "fast-import",
                    "--done",
                    "--export-marks=marks",
                    "--quiet",
                ],
                &[
                    "rgit",
                    "fast-export",
                    "--all",
                    "--signed-tags=verbatim",
                    "--no-data",
                ],
                &["rgit", "branch", "-avv", "--contains", "HEAD", "topic*"],
                &["rgit", "branch", "-u", "origin/main"],
                &["rgit", "ls-tree", "-r", "-t", "-l", "HEAD"],
                &["rgit", "ls-tree", "--format=%(path)", "--abbrev=8", "HEAD"],
                &["rgit", "add", "-u"],
                &["rgit", "checkout", "-B", "topic", "@{u}"],
                &["rgit", "checkout", "--ours", "--", "path"],
                &["rgit", "commit", "-am", "subject"],
                &["rgit", "read-tree", "-m", "-u", "base", "next"],
                &["rgit", "update-index", "--add", "--chmod=+x", "path"],
                &["rgit", "update-index", "-z", "--index-info"],
                &["rgit", "update-index", "--refresh"],
                &["rgit", "diff-tree", "-r", "--stdin"],
                &["rgit", "diff-tree", "--numstat", "--exit-code", "HEAD"],
                &["rgit", "diff-tree", "--stat", "--summary", "-p", "HEAD"],
                &["rgit", "diff-index", "--cached", "HEAD"],
                &[
                    "rgit",
                    "diff-index",
                    "--find-copies-harder",
                    "--find-copies",
                    "-p",
                    "HEAD",
                ],
                &[
                    "rgit",
                    "diff-tree",
                    "-r",
                    "-t",
                    "--break-rewrites",
                    "--name-status",
                    "HEAD",
                ],
                &[
                    "rgit",
                    "log",
                    "--cc",
                    "--color-moved",
                    "--stat",
                    "-p",
                    "--since-as-filter=2026-01-01",
                ],
                &["rgit", "show", "--raw", "--binary", "--numstat"],
                &["rgit", "diff-files", "--quiet"],
                &[
                    "rgit",
                    "check-ref-format",
                    "--normalize",
                    "refs/heads/topic",
                ],
                &["rgit", "stage", "-A", "--no-patch", "--sparse"],
                &[
                    "rgit",
                    "pull",
                    "--all",
                    "--autostash",
                    "--depth=1",
                    "--allow-unrelated-histories",
                    "--no-ff",
                    "--stat",
                    "--dry-run",
                    "--no-commit",
                    "--no-edit",
                    "--append",
                    "--force",
                    "-q",
                    "-v",
                    "origin",
                    "main",
                ],
                &[
                    "rgit",
                    "range-diff",
                    "--color=always",
                    "--stat",
                    "--no-patch",
                    "--abbrev=10",
                    "--no-abbrev",
                    "--creation-factor=60",
                    "-q",
                    "-z",
                    "--dual-color",
                    "--left-only",
                    "--no-notes",
                    "old...new",
                ],
                &[
                    "rgit",
                    "diff-pairs",
                    "--no-patch",
                    "--color=always",
                    "--shortstat",
                    "--summary",
                    "--full-index",
                    "--binary",
                ],
                &[
                    "rgit",
                    "format-patch",
                    "-q",
                    "--stat",
                    "--start-number=5",
                    "-k",
                    "--numbered-files",
                    "--binary",
                    "--full-index",
                    "--no-abbrev",
                    "--no-renames",
                    "HEAD~1",
                ],
                &[
                    "rgit",
                    "am",
                    "--quit",
                    "-q",
                    "--no-signoff",
                    "-k",
                    "--committer-date-is-author-date",
                    "--ignore-date",
                ],
                &[
                    "rgit",
                    "pack-objects",
                    "-q",
                    "--progress",
                    "--all-progress",
                    "--local",
                    "--honor-pack-keep",
                    "--threads=1",
                    "--stdout",
                ],
                &[
                    "rgit",
                    "grep",
                    "-q",
                    "-z",
                    "--color=always",
                    "--full-name",
                    "-m",
                    "2",
                    "--no-line-number",
                    "--no-heading",
                    "--no-break",
                    "pattern",
                ],
                &["rgit", "tag", "-v", "v1"],
            ];
            for &args in CASES {
                assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
            }
        })?;
        assert!(worker.join().is_ok());
        Ok(())
    }

    #[test]
    fn all_subcommands_pass_clap_debug_assert_and_include_stage() {
        let cmd = Cli::command();
        let names: Vec<&str> = cmd.get_subcommands().map(|sub| sub.get_name()).collect();
        assert!(
            names.contains(&"stage"),
            "missing first-class `stage` subcommand"
        );
        assert!(
            names.len() >= 135,
            "expected at least 135 top-level subcommands, found {}",
            names.len()
        );
        cmd.debug_assert();
    }

    #[test]
    fn dates_match_git_internal_and_iso_forms() {
        // `date -u -d 2026-01-01T00:00:00Z +%s` = 1767225600.
        assert_eq!(parse_date("2026-01-01T00:00:00Z"), Some((1_767_225_600, 0)));
        assert_eq!(
            parse_date("2026-01-01 02:30:00+02:30"),
            Some((1_767_225_600, 150))
        );
        assert_eq!(
            parse_date("2025-12-31T19:00:00-0500"),
            Some((1_767_225_600, -300))
        );
        assert_eq!(parse_date("@1767225600 +0000"), Some((1_767_225_600, 0)));
        assert_eq!(parse_date("1767225600 -0130"), Some((1_767_225_600, -90)));
        assert_eq!(parse_date("2000-02-29T00:00:00Z"), Some((951_782_400, 0)));
        assert_eq!(parse_date("1969-12-31T23:59:59Z"), Some((-1, 0)));
        for invalid in [
            "",
            "yesterday",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00+0060",
            "@1767225600 0000",
            "2026/01/01T00:00:00Z",
            "2026-01-01T-1:00:00Z",
            "2026-01-01T00:-5:00Z",
            "@@1767225600 +0000",
            "-5 +0000",
        ] {
            assert_eq!(parse_date(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn messages_follow_c_git_whitespace_cleanup() {
        assert_eq!(stripspace(b"a  \nb"), b"a\nb\n");
        assert_eq!(stripspace(b"\n\nsubject\n"), b"subject\n");
        assert_eq!(stripspace(b"a\n\n\n\nb\n"), b"a\n\nb\n");
        assert_eq!(stripspace(b"\nx\n"), b"x\n");
        assert_eq!(stripspace(b"  \n\t\n"), b"");
        assert_eq!(
            stripspace(b"keep  inner\tspace  \n\n"),
            b"keep  inner\tspace\n"
        );
    }

    #[test]
    fn identities_drop_crud_like_c_git() {
        assert_eq!(without_crud(b"Test "), b"Test");
        assert_eq!(without_crud(b"  ,Jane Doe,; "), b"Jane Doe");
        assert_eq!(without_crud(b" .C,;"), b".C");
        assert_eq!(without_crud(b"<user@example.com>"), b"user@example.com");
        assert_eq!(without_crud(b"a<b>c\nd"), b"abcd");
        assert_eq!(without_crud(b" ;,: "), b"");
    }

    #[test]
    fn pathspecs_join_lexically_and_stay_inside_the_worktree() -> Result<()> {
        let join = |prefix: &[u8], path: &[u8]| repo_relative(prefix, BStr::new(path));
        assert_eq!(join(b"", b".")?, b".");
        assert_eq!(join(b"", b"./a//b/")?, b"a/b/");
        assert_eq!(join(b"", b"./")?, b".");
        assert_eq!(join(b"sub/dir", b"../x")?, b"sub/x");
        assert_eq!(join(b"sub", b"..")?, b".");
        assert_eq!(join(b"", b"caf\xe9")?, b"caf\xe9");
        assert!(join(b"sub", b"../..").is_err());
        assert!(join(b"", b"/abs").is_err());
        assert!(join(b"", b":(glob)*").is_err());
        assert!(join(b"", b"").is_err());
        assert_eq!(join(b"sub", b"dir/")?, b"sub/dir/");
        Ok(())
    }

    #[test]
    fn cli_config_overrides_propagate_to_status_diff_and_add() -> Result<()> {
        use std::fs::{self, File, FileTimes};
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root)?;
        let empty_global = tmp.path().join("gitconfig");
        fs::write(&empty_global, b"")?;
        let run_cli = |args: &[&str]| -> RunOutput {
            run_in_process(RunRequest {
                cwd: root.clone(),
                args: args.iter().map(OsString::from).collect(),
                stdin: Vec::new(),
                env: vec![
                    (
                        OsString::from("GIT_CONFIG_NOSYSTEM"),
                        Some(OsString::from("1")),
                    ),
                    (
                        OsString::from("GIT_CONFIG_GLOBAL"),
                        Some(empty_global.clone().into_os_string()),
                    ),
                    (
                        OsString::from("GIT_AUTHOR_NAME"),
                        Some(OsString::from("Test")),
                    ),
                    (
                        OsString::from("GIT_AUTHOR_EMAIL"),
                        Some(OsString::from("test@example.com")),
                    ),
                    (
                        OsString::from("GIT_COMMITTER_NAME"),
                        Some(OsString::from("Test")),
                    ),
                    (
                        OsString::from("GIT_COMMITTER_EMAIL"),
                        Some(OsString::from("test@example.com")),
                    ),
                ],
            })
        };

        for setup in [
            &["init", "-q", "-b", "main"][..],
            &["config", "--local", "rgit.apfsGenCache", "never"],
        ] {
            let out = run_cli(setup);
            assert_eq!(
                out.status_code,
                0,
                "{setup:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let past = SystemTime::now() - Duration::from_secs(3600);
        let total = 16usize;
        for i in 0..total {
            let rel = root.join(format!("dir/f{i:02}.txt"));
            if let Some(parent) = rel.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&rel, format!("content {i}\n"))?;
            File::options()
                .write(true)
                .open(&rel)?
                .set_times(FileTimes::new().set_modified(past))?;
        }
        for setup in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
            let out = run_cli(setup);
            assert_eq!(
                out.status_code,
                0,
                "{setup:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        for args in [
            &["status", "--porcelain=v1"][..],
            &["diff", "--name-status"],
            &["add", "-u"],
        ] {
            let (out, counts) = rgit_core::diff_plumbing::measure_worktree_io(|| run_cli(args));
            assert_eq!(out.status_code, 0, "{args:?}: {:?}", out.stderr);
            assert!(out.stdout.is_empty());
            assert_eq!(counts.file_reads, 0, "{args:?}: {counts:?}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = root.join("dir/f00.txt");
            fs::write(&file, b"changed 0\n")?;
            File::options()
                .write(true)
                .open(&file)?
                .set_times(FileTimes::new().set_modified(past))?;
            for (key, last) in [
                ("core.trustctime=false", "CORE.TRUSTCTIME=true"),
                ("core.checkStat=minimal", "core.checkstat=default"),
            ] {
                for args in [
                    &["status", "--porcelain=v1"][..],
                    &["diff", "--name-status"],
                ] {
                    let mut options = vec!["-c", key];
                    options.extend_from_slice(args);
                    let out = run_cli(&options);
                    assert_eq!(out.status_code, 0);
                    assert!(out.stdout.is_empty(), "{options:?}");
                    options.splice(2..2, ["-c", last]);
                    let out = run_cli(&options);
                    assert_eq!(out.status_code, 0);
                    assert!(!out.stdout.is_empty(), "{options:?}");
                }
                assert_eq!(run_cli(&["-c", key, "add", "-u"]).status_code, 0);
                assert_eq!(
                    run_cli(&["status", "--porcelain=v1"]).stdout,
                    b" M dir/f00.txt\n"
                );
            }
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
            let out = run_cli(&[
                "-c",
                "core.checkStat=minimal",
                "-c",
                "core.fileMode=false",
                "status",
                "--porcelain=v1",
            ]);
            assert_eq!(out.status_code, 0);
            assert!(out.stdout.is_empty());
        }
        Ok(())
    }

    #[test]
    fn fast_parse_matches_clap_for_all_w20_subcommands() -> Result<()> {
        let fast_cases: &[&[&str]] = &[
            // rev-parse
            &["rgit", "rev-parse", "HEAD"],
            &["rgit", "rev-parse", "--short", "HEAD"],
            &["rgit", "rev-parse", "--short=12", "--verify", "HEAD"],
            &["rgit", "rev-parse", "--git-dir"],
            &["rgit", "rev-parse", "--show-toplevel"],
            &["rgit", "rev-parse", "--is-inside-work-tree"],
            &["rgit", "rev-parse", "--abbrev-ref", "HEAD"],
            &["rgit", "rev-parse", "--", "foo", "--bar"],
            &["rgit", "rev-parse", "HEAD", "--", "file.txt"],
            &[
                "rgit",
                "-c",
                "core.abbrev=8",
                "rev-parse",
                "--short",
                "HEAD",
            ],
            // count-objects
            &["rgit", "count-objects"],
            &["rgit", "count-objects", "-v"],
            &["rgit", "count-objects", "-H"],
            &["rgit", "count-objects", "--verbose", "--human-readable"],
            &["rgit", "count-objects", "-vH"],
            &["rgit", "count-objects", "-Hv"],
            // cat-file
            &["rgit", "cat-file", "--batch-check"],
            &[
                "rgit",
                "cat-file",
                "--batch-check=%(objectname) %(objectsize)",
            ],
            &["rgit", "cat-file", "--batch"],
            &[
                "rgit",
                "cat-file",
                "--batch-check",
                "--batch-all-objects",
                "--unordered",
            ],
            &["rgit", "cat-file", "--batch", "--buffer", "-z"],
            &["rgit", "cat-file", "--batch-check", "-Z", "--no-buffer"],
            &["rgit", "cat-file", "-t", "HEAD"],
            &["rgit", "cat-file", "-s", "HEAD"],
            &["rgit", "cat-file", "-p", "HEAD"],
            &["rgit", "cat-file", "-e", "HEAD"],
            &["rgit", "cat-file", "commit", "HEAD"],
            // merge-base
            &["rgit", "merge-base", "HEAD", "main"],
            &["rgit", "merge-base", "--is-ancestor", "HEAD~5", "HEAD"],
            &["rgit", "merge-base", "--independent", "a", "b", "c"],
            &["rgit", "merge-base", "--all", "a", "b"],
            &["rgit", "merge-base", "-a", "--octopus", "a", "b", "c"],
            &["rgit", "merge-base", "--fork-point", "main", "topic"],
            // rev-list
            &["rgit", "rev-list", "HEAD"],
            &["rgit", "rev-list", "--count", "HEAD"],
            &["rgit", "rev-list", "--first-parent", "-n", "10", "HEAD"],
            &["rgit", "rev-list", "-50", "--reverse", "HEAD"],
            &["rgit", "rev-list", "--max-count=5", "--topo-order", "--all"],
            &[
                "rgit",
                "rev-list",
                "--date-order",
                "--branches=main*",
                "--tags",
                "--remotes",
            ],
            &[
                "rgit",
                "rev-list",
                "HEAD",
                "--not",
                "main",
                "--",
                "src/lib.rs",
            ],
            &[
                "rgit",
                "rev-list",
                "--objects",
                "--no-object-names",
                "--use-bitmap-index",
                "HEAD",
            ],
            // tag
            &["rgit", "tag"],
            &["rgit", "tag", "-l"],
            &["rgit", "tag", "--list", "--sort=-v:refname", "v*"],
            &[
                "rgit",
                "tag",
                "--sort",
                "creatordate",
                "--format=%(refname:short)",
            ],
            &["rgit", "tag", "-i", "--no-color", "v1*"],
            // branch
            &["rgit", "branch"],
            &["rgit", "branch", "-a"],
            &["rgit", "branch", "-r", "--no-color"],
            &["rgit", "branch", "-v"],
            &["rgit", "branch", "-vv"],
            &["rgit", "branch", "-avv"],
            &["rgit", "branch", "--show-current"],
            &[
                "rgit",
                "branch",
                "--list",
                "--sort=-committerdate",
                "feat/*",
            ],
            // for-each-ref
            &["rgit", "for-each-ref"],
            &[
                "rgit",
                "for-each-ref",
                "--format=%(refname:short) %(objectname:short)",
                "refs/heads",
            ],
            &[
                "rgit",
                "for-each-ref",
                "--sort=-committerdate",
                "--count=10",
                "refs/tags",
            ],
            &[
                "rgit",
                "for-each-ref",
                "--ignore-case",
                "--omit-empty",
                "--include-root-refs",
            ],
            // merge-tree
            &["rgit", "merge-tree", "--write-tree", "HEAD", "main"],
            &[
                "rgit",
                "merge-tree",
                "--write-tree",
                "--messages",
                "--name-only",
                "a",
                "b",
            ],
            &[
                "rgit",
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "--merge-base=base",
                "a",
                "b",
            ],
            &[
                "rgit",
                "merge-tree",
                "--write-tree",
                "-z",
                "--allow-unrelated-histories",
                "a",
                "b",
            ],
            // log
            &["rgit", "log"],
            &["rgit", "log", "-n", "10", "--oneline"],
            &["rgit", "log", "-50", "--first-parent", "--", "src/lib.rs"],
            &["rgit", "log", "--stat", "--merges", "-c", "HEAD~5..HEAD"],
            &["rgit", "log", "--raw", "--cc", "--topo-order", "HEAD"],
            &["rgit", "log", "--follow", "--oneline", "--", "README.md"],
            &[
                "rgit",
                "log",
                "--format=%H %s",
                "--date-order",
                "-n20",
                "HEAD",
            ],
            // show
            &["rgit", "show"],
            &["rgit", "show", "HEAD"],
            &["rgit", "show", "--stat", "HEAD"],
            &["rgit", "show", "--oneline", "--cc", "HEAD"],
            &["rgit", "show", "-s", "--format=format:%H%n%s", "HEAD"],
            &["rgit", "show", "--no-patch", "HEAD~1"],
            &["rgit", "show", "--raw", "HEAD", "--", "Cargo.toml"],
        ];

        for raw in fast_cases {
            let argv = normalize_args(raw.iter().map(OsString::from));
            let fast = fast_parse_cli(&argv)
                .unwrap_or_else(|| panic!("expected fast_parse_cli to accept {raw:?}"));
            let FastParsed::Cli(f_cli, f_sep, f_name, f_show_current) = fast else {
                panic!("expected FastParsed::Cli for {raw:?}");
            };
            let mut err_out = Vec::new();
            let ClapFallback::Parsed(c_cli, c_sep, c_name, c_show_current) =
                parse_clap_fallback(&argv, &mut err_out)?
            else {
                panic!("expected ClapFallback::Parsed for {raw:?}");
            };
            assert_eq!(f_cli.options, c_cli.options, "options mismatch for {raw:?}");
            assert_eq!(f_sep, c_sep, "separator mismatch for {raw:?}");
            assert_eq!(f_name, c_name, "subcommand mismatch for {raw:?}");
            assert_eq!(
                f_show_current, c_show_current,
                "show_current mismatch for {raw:?}"
            );
            match (f_cli.command, c_cli.command) {
                (
                    Command::MetadataQuery(query_cli::MetadataQuery::RevParse(a)),
                    Command::MetadataQuery(query_cli::MetadataQuery::RevParse(b)),
                ) => assert_eq!(a, b, "rev-parse mismatch for {raw:?}"),
                (
                    Command::PackPlumbing(pack_plumbing_cli::PackPlumbing::CountObjects(a)),
                    Command::PackPlumbing(pack_plumbing_cli::PackPlumbing::CountObjects(b)),
                ) => assert_eq!(a, b, "count-objects mismatch for {raw:?}"),
                (
                    Command::Object(plumbing_cli::ObjectCommand::CatFile(a)),
                    Command::Object(plumbing_cli::ObjectCommand::CatFile(b)),
                ) => assert_eq!(a, b, "cat-file mismatch for {raw:?}"),
                (
                    Command::Core(CoreCommand::MergeBase(a)),
                    Command::Core(CoreCommand::MergeBase(b)),
                ) => assert_eq!(a, b, "merge-base mismatch for {raw:?}"),
                (
                    Command::Core(CoreCommand::RevList(a)),
                    Command::Core(CoreCommand::RevList(b)),
                ) => assert_eq!(a, b, "rev-list mismatch for {raw:?}"),
                (
                    Command::Daily(daily::DailyCommand::Tag(a)),
                    Command::Daily(daily::DailyCommand::Tag(b)),
                ) => assert_eq!(a, b, "tag mismatch for {raw:?}"),
                (Command::Core(CoreCommand::Branch(a)), Command::Core(CoreCommand::Branch(b))) => {
                    assert_eq!(a, b, "branch mismatch for {raw:?}")
                }
                (
                    Command::Object(plumbing_cli::ObjectCommand::ForEachRef(a)),
                    Command::Object(plumbing_cli::ObjectCommand::ForEachRef(b)),
                ) => assert_eq!(a, b, "for-each-ref mismatch for {raw:?}"),
                (
                    Command::TreePlumbing(tree_plumbing_cli::TreePlumbingCommand::MergeTree(a)),
                    Command::TreePlumbing(tree_plumbing_cli::TreePlumbingCommand::MergeTree(b)),
                ) => assert_eq!(a, b, "merge-tree mismatch for {raw:?}"),
                (
                    Command::History(history_cli::HistoryCommand::Log(a)),
                    Command::History(history_cli::HistoryCommand::Log(b)),
                ) => assert_eq!(a, b, "log mismatch for {raw:?}"),
                (
                    Command::Daily(daily::DailyCommand::Show(a)),
                    Command::Daily(daily::DailyCommand::Show(b)),
                ) => assert_eq!(a, b, "show mismatch for {raw:?}"),
                _ => panic!("command variant mismatch for {raw:?}"),
            }
        }

        // Cases that MUST fall back to Clap (`None`) so help, conflicts, errors,
        // or complex options stay 100% Clap-authoritative.
        let fallback_cases: &[&[&str]] = &[
            &["rgit", "rev-parse", "--help"],
            &["rgit", "rev-parse", "-h"],
            &["rgit", "rev-parse", "-p", "HEAD"],
            &["rgit", "count-objects", "--help"],
            &["rgit", "count-objects", "-v", "-v"],
            &["rgit", "count-objects", "extra"],
            &["rgit", "cat-file", "-t", "-s", "HEAD"],
            &["rgit", "cat-file", "--filters", "HEAD"],
            &["rgit", "cat-file", "-z", "-Z", "--batch-check"],
            &["rgit", "merge-base", "-a", "--is-ancestor", "a", "b"],
            &["rgit", "merge-base", "--octopus", "--independent", "a", "b"],
            &["rgit", "rev-list", "--stdin"],
            &["rgit", "rev-list", "-"],
            &["rgit", "rev-list", ""],
            &["rgit", "tag", "-a", "v1", "-m", "msg"],
            &["rgit", "tag", "-d", "v1"],
            &["rgit", "branch", "-d", "topic"],
            &["rgit", "branch", "-u", "origin/main"],
            &["rgit", "for-each-ref", "--stdin"],
            &["rgit", "for-each-ref", "--shell"],
            &["rgit", "merge-tree", "a", "b"],
            &[
                "rgit",
                "merge-tree",
                "--write-tree",
                "--messages",
                "--no-messages",
                "a",
                "b",
            ],
            &["rgit", "log", "--stat", "--raw"],
            &["rgit", "log", "-S", "needle"],
            &["rgit", "log", "-"],
            &["rgit", "show", "-s", "--name-only", "HEAD"],
            &["rgit", "show", "-s", "--stat", "HEAD"],
            &["rgit", "show", "--remerge-diff", "HEAD"],
        ];
        for raw in fallback_cases {
            let argv = normalize_args(raw.iter().map(OsString::from));
            assert!(
                fast_parse_cli(&argv).is_none(),
                "expected fast_parse_cli to fall back to Clap for {raw:?}"
            );
        }
        Ok(())
    }
}
