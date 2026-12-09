use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{ArgGroup, ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use rgit_core::transport::{
    self, CloneOptions, FetchOptions, HttpCredential, Lease, Options, PullPolicy, PushOptions,
    PushRef, PushStatus, SshCredential, TagDifference,
};
use rgit_core::write::{
    AmendRequest, CommitRequest, HistoryAction, HistoryKind, HistoryOutcome, InitOptions,
    LocalRepository, MergePolicy, ObjectFormat, RefFormat, ResetMode, Signature, SwitchTarget,
    Worktree, WorktreeTarget,
};
use rgit_core::{BStr, DiffSource, GraphLimits, Repository, UntrackedMode};

mod daily;
mod history_cli;
mod investigation;
mod maintenance;
mod patch_cli;
mod plumbing_cli;
mod porcelain_v2;
mod pretty;
mod query_cli;
mod ref_format;
mod signing_cli;
mod sparse_cli;
mod tree_plumbing_cli;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(
    name = "rgit",
    version,
    about = "An experimental rewrite of Git using Rust."
)]
struct Cli {
    /// Run as if started in this directory (one -C is supported).
    #[arg(short = 'C', default_value = ".", global = true)]
    directory: PathBuf,
    #[command(subcommand)]
    command: Command,
}

// Keep clap's generated builder frames bounded as subcommands are added.
#[derive(Subcommand)]
enum Command {
    /// Merge two commit trees without touching the index or worktree.
    MergeTree(Box<tree_plumbing_cli::MergeTreeArgs>),
    /// Compare two versions of a commit series.
    RangeDiff(Box<tree_plumbing_cli::RangeDiffArgs>),
    /// Store a tree for the current index.
    WriteTree(Box<tree_plumbing_cli::WriteTreeArgs>),
    /// Load or merge trees into the index.
    ReadTree(Box<tree_plumbing_cli::ReadTreeArgs>),
    /// Edit the index atomically.
    UpdateIndex(Box<tree_plumbing_cli::UpdateIndexArgs>),
    /// Compare trees or a commit and its parent.
    DiffTree(Box<tree_plumbing_cli::DiffTreeArgs>),
    /// Compare a tree with the index or working tree.
    DiffIndex(Box<tree_plumbing_cli::DiffIndexArgs>),
    /// Compare the index with tracked worktree files.
    DiffFiles(Box<tree_plumbing_cli::DiffFilesArgs>),
    /// Validate and optionally normalize a reference name.
    CheckRefFormat(Box<tree_plumbing_cli::CheckRefFormatArgs>),
    #[command(flatten)]
    Workflow(WorkflowCommand),
    #[command(flatten)]
    History(history_cli::HistoryCommand),
    #[command(flatten)]
    Daily(daily::DailyCommand),
    #[command(flatten)]
    Signing(signing_cli::SigningCommand),
    /// List, create, delete or rename a local branch.
    Branch(Box<BranchArgs>),
    /// Switch branches or check out a commit.
    Switch(Box<SwitchArgs>),
    /// Reset HEAD, optionally replacing the index and working files.
    Reset(Box<ResetArgs>),
    /// Manage linked worktrees.
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommand,
    },
    /// Resolve one revision or inspect repository paths.
    Repack(Box<maintenance::Repack>),
    Gc,
    CommitGraph {
        #[command(subcommand)]
        action: maintenance::CommitGraph,
    },
    Fsck(Box<maintenance::Fsck>),
    Clean(Box<maintenance::Clean>),
    #[command(flatten)]
    Metadata(query_cli::MetadataCommand),
    /// Manage the sparse worktree projection.
    SparseCheckout {
        #[command(subcommand)]
        action: sparse_cli::SparseCheckout,
    },
    #[command(flatten)]
    Object(plumbing_cli::ObjectCommand),
    Apply(Box<patch_cli::Apply>),
    FormatPatch(Box<patch_cli::FormatPatch>),
    Am(Box<patch_cli::Am>),
    /// List references and their object IDs, without peeling tags.
    ShowRef,
    /// Inspect staged and unstaged changes without refreshing the index.
    Status(Box<StatusArgs>),
    /// Trace lines to the commits that introduced them.
    Blame(Box<investigation::BlameArgs>),
    /// Search history for the first bad commit.
    Bisect {
        #[command(subcommand)]
        command: investigation::BisectCommand,
    },
    /// Show a reference's updates, newest first.
    Reflog(Box<investigation::ReflogArgs>),
    /// Summarize commits by author.
    Shortlog(Box<investigation::ShortlogArgs>),
    /// Exchange native Git bundles.
    Bundle {
        #[command(subcommand)]
        command: investigation::BundleCommand,
    },
    /// Export a committed tree as tar or gzip-compressed tar.
    Archive(Box<investigation::ArchiveArgs>),
    /// Show staged or unstaged changes, without invoking external diff drivers.
    Diff(Box<DiffArgs>),
    /// List index paths and optionally their object IDs, modes and stages.
    LsFiles {
        #[arg(short = 's', long)]
        stage: bool,
        #[arg(short = 'u', long)]
        unmerged: bool,
        #[arg(short = 'z')]
        nul: bool,
    },
    /// Recursively list a tree, without accessing working files.
    LsTree {
        #[arg(short = 'r', required = true)]
        recursive: bool,
        #[arg(long)]
        name_only: bool,
        #[arg(short = 'z')]
        nul: bool,
        revision: OsString,
    },
    /// Find best common ancestors, or test whether one commit is an ancestor.
    MergeBase {
        #[arg(short = 'a', long, conflicts_with = "is_ancestor")]
        all: bool,
        #[arg(long)]
        is_ancestor: bool,
        left: OsString,
        right: OsString,
    },
    /// List reachable commits and objects.
    RevList(Box<history_cli::RevList>),
}

#[derive(Subcommand)]
enum WorkflowCommand {
    /// List references advertised by a repository.
    LsRemote {
        #[arg(default_value = "origin")]
        remote: OsString,
    },
    /// Clone into a new directory.
    Clone(Box<CloneArgs>),
    /// Fetch branches and tags without updating the worktree.
    Fetch(Box<FetchArgs>),
    /// Fetch a remote branch, then integrate it with an explicit policy.
    Pull(Box<PullArgs>),
    /// Integrate one commit or resume a stopped merge.
    Merge(Box<MergeArgs>),
    /// Apply commits in the order given.
    CherryPick(Box<ReplayArgs>),
    /// Reverse commits in the order given.
    Revert(Box<ReplayArgs>),
    /// Replay a linear range of commits onto another base.
    Rebase(Box<RebaseArgs>),
    /// Push branch or tag updates.
    Push(Box<PushArgs>),
    /// Create an empty repository (experimental; never reinitializes).
    Init(Box<InitArgs>),
    /// Manage the reference store.
    Refs {
        #[command(subcommand)]
        action: RefsCommand,
    },
    /// Stage literal paths or directories (experimental; no pathspec magic).
    Add {
        #[arg(required = true, allow_hyphen_values = false)]
        paths: Vec<OsString>,
    },
    /// Record the index as a new commit on HEAD (experimental; no hooks).
    Commit(Box<CommitArgs>),
}

// Keep argument construction out of the top-level parser frame.
#[derive(Args)]
#[command(group(ArgGroup::new("pull_policy").required(true).args(["ff_only", "no_rebase", "rebase"])))]
struct PullArgs {
    #[arg(long)]
    ff_only: bool,
    #[arg(long)]
    no_rebase: bool,
    #[arg(long)]
    rebase: bool,
    remote: Option<OsString>,
    #[arg(requires = "remote")]
    branch: Option<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("merge_action").required(true).args(["target", "resume", "abort"])))]
#[command(group(ArgGroup::new("merge_policy").args(["ff_only", "no_ff"])))]
struct MergeArgs {
    #[arg(long, requires = "target")]
    ff_only: bool,
    #[arg(long, requires = "target")]
    no_ff: bool,
    #[arg(short = 'm', long = "message", conflicts_with = "abort")]
    messages: Vec<OsString>,
    #[arg(long = "continue")]
    resume: bool,
    #[arg(long)]
    abort: bool,
    target: Option<OsString>,
}

#[derive(Args)]
struct InitArgs {
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long)]
    bare: bool,
    #[arg(short = 'b', long, value_name = "NAME")]
    initial_branch: Option<OsString>,
    #[arg(long, value_name = "FORMAT", default_value = "sha1")]
    object_format: String,
    #[arg(long, value_enum, default_value = "files")]
    ref_format: RefFormatArg,
    /// Distinct id: `directory` is the global `-C` argument.
    #[arg(value_name = "DIRECTORY")]
    target: Option<PathBuf>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("branch_action").args(["delete", "force_delete", "move_branch"])))]
struct BranchArgs {
    #[arg(short = 'd', long)]
    delete: bool,
    #[arg(short = 'D')]
    force_delete: bool,
    #[arg(short = 'm', long = "move")]
    move_branch: bool,
    name: Option<OsString>,
    start: Option<OsString>,
}

#[derive(Args)]
struct SwitchArgs {
    #[arg(short = 'c', long, conflicts_with = "detach")]
    create: Option<OsString>,
    #[arg(long)]
    detach: bool,
    target: Option<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("reset_mode").args(["soft", "mixed", "hard"])))]
struct ResetArgs {
    #[arg(long)]
    soft: bool,
    #[arg(long)]
    mixed: bool,
    #[arg(long)]
    hard: bool,
    #[arg(default_value = "HEAD")]
    revision: OsString,
}

#[derive(Args)]
struct StatusArgs {
    #[arg(long, num_args = 0..=1, default_missing_value = "v1", require_equals = true)]
    porcelain: Option<String>,
    #[arg(short = 's', long)]
    short: bool,
    #[arg(short = 'b', long)]
    branch: bool,
    #[arg(long)]
    ignored: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long)]
    no_renames: bool,
    #[arg(short = 'u', long, default_value = "normal", num_args = 0..=1, default_missing_value = "all")]
    untracked_files: String,
}

#[derive(Args)]
#[group(skip)]
struct DiffArgs {
    #[arg(long, alias = "staged")]
    cached: bool,
    #[arg(long, conflicts_with = "name_status")]
    name_only: bool,
    #[arg(long)]
    name_status: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(long)]
    exit_code: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(short = 'M', long, num_args = 0..=1, default_missing_value = "50%", require_equals = true, overrides_with = "no_renames")]
    find_renames: Option<String>,
    #[arg(long, conflicts_with_all = ["name_only", "name_status"])]
    stat: bool,
    #[arg(long)]
    no_ext_diff: bool,
    #[arg(long)]
    no_textconv: bool,
    #[arg(num_args = 0..=2)]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
struct CommitArgs {
    #[command(flatten)]
    signing: signing_cli::CommitSigning,
    #[arg(long, conflicts_with_all = ["squash", "amend"])]
    fixup: Option<OsString>,
    #[arg(long, conflicts_with = "amend")]
    squash: Option<OsString>,
    #[arg(short = 'm', long = "message", value_name = "MSG")]
    messages: Vec<OsString>,
    #[arg(long)]
    amend: bool,
    #[arg(long, requires = "amend")]
    no_edit: bool,
    #[arg(long, requires = "amend")]
    reset_author: bool,
    #[arg(long)]
    allow_empty: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
#[command(group(ArgGroup::new("rebase_action").required(true).args(["upstream", "resume", "skip", "abort"])))]
struct RebaseArgs {
    #[command(flatten)]
    recovery: RecoveryArgs,
    #[arg(long, requires = "upstream")]
    onto: Option<OsString>,
    #[arg(long, requires = "upstream")]
    autosquash: bool,
    upstream: Option<OsString>,
}

#[derive(Args)]
struct CloneArgs {
    #[arg(long)]
    bare: bool,
    #[arg(short = 'n', long)]
    no_checkout: bool,
    #[arg(long)]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    single_branch: bool,
    #[arg(short = 'b', long)]
    branch: Option<OsString>,
    remote: OsString,
    target: Option<PathBuf>,
}

#[derive(Args)]
struct FetchArgs {
    #[arg(long)]
    prune: bool,
    #[arg(long)]
    tags: bool,
    #[arg(long, conflicts_with = "unshallow")]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    unshallow: bool,
    #[arg(default_value = "origin")]
    remote: OsString,
}

#[derive(Args)]
struct PushArgs {
    #[arg(long)]
    force: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "")]
    force_with_lease: Vec<OsString>,
    #[arg(long)]
    delete: bool,
    #[arg(long, conflicts_with = "delete")]
    tags: bool,
    remote: Option<OsString>,
    refspecs: Vec<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("replay_action").required(true).args(["revisions", "resume", "skip", "abort"])))]
struct ReplayArgs {
    #[command(flatten)]
    recovery: RecoveryArgs,
    revisions: Vec<OsString>,
}

#[derive(Args)]
struct RecoveryArgs {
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
enum WorktreeCommand {
    /// Create a linked worktree, trying copy-on-write on eligible filesystems.
    Add {
        #[arg(short = 'b', conflicts_with = "detach")]
        branch: Option<OsString>,
        #[arg(long)]
        detach: bool,
        /// Try copy-on-write when supported (also the default).
        #[arg(long)]
        cow: bool,
        path: PathBuf,
        start: Option<OsString>,
    },
    /// List the main and linked worktrees.
    List {
        #[arg(long)]
        porcelain: bool,
        #[arg(short = 'z', requires = "porcelain")]
        nul: bool,
    },
    /// Remove a linked worktree.
    Remove {
        #[arg(short = 'f', long)]
        force: bool,
        path: PathBuf,
    },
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

#[derive(Subcommand)]
enum RefsCommand {
    /// Convert refs and reflogs to a different backend.
    Migrate {
        #[arg(long, value_enum)]
        ref_format: RefFormatArg,
        #[arg(long)]
        dry_run: bool,
    },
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

fn normalize_args() -> Vec<OsString> {
    let mut args = std::env::args_os().collect::<Vec<_>>();
    let mut command = None;
    let mut directory = false;
    for arg in args.iter_mut().skip(1) {
        if directory {
            directory = false;
            continue;
        }
        if *arg == "-C" {
            directory = true;
            continue;
        }
        if *arg == "--" {
            break;
        }
        let Some(text) = arg.to_str() else { continue };
        match command {
            None if !text.starts_with('-') => command = Some(matches!(text, "diff" | "diff-tree")),
            Some(true) => {
                if let Some(value) = text
                    .strip_prefix("-M")
                    .filter(|value| !value.is_empty() && !value.starts_with('='))
                {
                    *arg = format!("--find-renames={value}").into();
                }
            }
            _ => {}
        }
    }
    args
}

fn main() -> ExitCode {
    let mut matches = Cli::command().get_matches_from(normalize_args());
    // The extended rev-list route shares the original arguments and their IDs.
    let rev_list = matches.subcommand_matches("rev-list").cloned();
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    match run(cli, rev_list.as_ref(), &mut io::stdout().lock()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            // Match Unix pipelines without turning an ordinary early reader exit
            // into a Rust panic. Other write failures remain visible.
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            {
                return ExitCode::SUCCESS;
            }
            eprintln!("fatal: {error}");
            ExitCode::from(128)
        }
    }
}

fn run(cli: Cli, rev_list: Option<&ArgMatches>, out: &mut impl Write) -> Result<u8> {
    // Canonicalize the explicit start directory, never process-global cwd.
    let directory = dunce::canonicalize(&cli.directory)?;
    if let Command::Workflow(WorkflowCommand::Init(args)) = &cli.command {
        let InitArgs {
            quiet,
            bare,
            initial_branch,
            object_format,
            ref_format,
            target,
        } = args.as_ref();
        let mut options = InitOptions {
            bare: *bare,
            object_format: match object_format.as_str() {
                "sha1" => ObjectFormat::Sha1,
                "sha256" => ObjectFormat::Sha256,
                other => return Err(format!("unknown hash algorithm '{other}'").into()),
            },
            ..InitOptions::default()
        };
        if let Some(branch) = initial_branch {
            options.initial_branch = os_bytes(branch)?.to_vec();
        }
        let target = target
            .as_ref()
            .map_or_else(|| directory.clone(), |path| directory.join(path));
        let repo = rgit_core::write::init_with_ref_format(&target, &options, (*ref_format).into())?;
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
    if let Some(code) = history_cli::run(&cli.command, rev_list, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = query_cli::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = run_local(&cli.command, &directory, out)? {
        return Ok(code);
    }
    if let Some(code) = run_transport(&cli.command, &directory, out)? {
        return Ok(code);
    }
    if let Some(code) = daily::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = investigation::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = tree_plumbing_cli::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = plumbing_cli::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = patch_cli::run(&cli.command, &directory, out)? {
        out.flush()?;
        return Ok(code);
    }
    if let Some(code) = signing_cli::run(&cli.command, &directory, out)? {
        return Ok(code);
    }
    let repo = match cli.command {
        Command::Diff(_)
        | Command::Status(_)
        | Command::ShowRef
        | Command::Workflow(WorkflowCommand::Refs { .. }) => {
            Repository::discover_history(&directory)?
        }
        Command::Workflow(WorkflowCommand::Merge(_))
        | Command::Workflow(WorkflowCommand::CherryPick(_))
        | Command::Workflow(WorkflowCommand::Revert(_))
        | Command::Workflow(WorkflowCommand::Rebase(_))
        | Command::Workflow(WorkflowCommand::Add { .. })
        | Command::Workflow(WorkflowCommand::Commit(_)) => {
            Repository::discover_integration(&directory)?
        }
        _ if maintenance::supported(&cli.command) => rgit_core::maintenance::discover(&directory)?,
        _ => Repository::discover(&directory)?,
    };
    if let Some(code) = maintenance::run(&cli.command, &repo, &directory, out)? {
        return Ok(code);
    }
    match cli.command {
        Command::MergeTree(_)
        | Command::RangeDiff(_)
        | Command::WriteTree(_)
        | Command::ReadTree(_)
        | Command::UpdateIndex(_)
        | Command::DiffTree(_)
        | Command::DiffIndex(_)
        | Command::DiffFiles(_)
        | Command::CheckRefFormat(_) => unreachable!("tree plumbing command was handled above"),
        Command::Apply(_) | Command::FormatPatch(_) | Command::Am(_) => {
            unreachable!("patch command was handled above")
        }
        Command::Blame(_)
        | Command::Bisect { .. }
        | Command::Reflog(_)
        | Command::Shortlog(_)
        | Command::Bundle { .. }
        | Command::Archive(_) => unreachable!("investigation command was handled above"),
        Command::Object(_) => unreachable!("plumbing command was handled above"),

        Command::Repack(_)
        | Command::Gc
        | Command::CommitGraph { .. }
        | Command::Fsck(_)
        | Command::Clean(_) => unreachable!("maintenance was handled above"),
        Command::Workflow(WorkflowCommand::Init(_))
        | Command::Workflow(WorkflowCommand::LsRemote { .. })
        | Command::Workflow(WorkflowCommand::Clone(_))
        | Command::Workflow(WorkflowCommand::Fetch(_))
        | Command::Workflow(WorkflowCommand::Pull(_))
        | Command::Workflow(WorkflowCommand::Push(_))
        | Command::Branch(_)
        | Command::Switch(_)
        | Command::Reset(_)
        | Command::Worktree { .. }
        | Command::History(_)
        | Command::Daily(_)
        | Command::Signing(_) => unreachable!("handled before discovery"),
        Command::Workflow(WorkflowCommand::Merge(args)) => {
            let MergeArgs {
                ff_only,
                no_ff,
                messages,
                resume,
                abort,
                target,
            } = *args;
            let request = integration_request(&repo, &messages)?;
            let result = if let Some(target) = target {
                let policy = if ff_only {
                    MergePolicy::FastForwardOnly
                } else if no_ff {
                    MergePolicy::NoFastForward
                } else {
                    MergePolicy::FastForward
                };
                repo.merge(os_bytes(&target)?, policy, &request)?
            } else {
                let recovery = RecoveryArgs {
                    resume,
                    skip: false,
                    abort,
                };
                repo.recover_history(
                    HistoryKind::Merge,
                    recovery
                        .action()
                        .ok_or("merge requires a target or recovery action")?,
                    &request,
                )?
            };
            return print_history(out, result);
        }
        Command::Workflow(WorkflowCommand::CherryPick(args)) => {
            return run_replay(out, &repo, HistoryKind::CherryPick, *args);
        }
        Command::Workflow(WorkflowCommand::Revert(args)) => {
            return run_replay(out, &repo, HistoryKind::Revert, *args);
        }
        Command::Workflow(WorkflowCommand::Rebase(args)) => {
            let RebaseArgs {
                recovery,
                onto,
                upstream,
                autosquash,
            } = *args;
            let request = integration_request(&repo, &[])?;
            let result = if let Some(action) = recovery.action() {
                repo.recover_history(HistoryKind::Rebase, action, &request)?
            } else {
                let upstream = upstream.as_deref().ok_or("rebase requires an upstream")?;
                repo.rebase_linear(
                    os_bytes(upstream)?,
                    onto.as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    autosquash,
                    &request,
                )?
            };
            return print_history(out, result);
        }
        Command::Workflow(WorkflowCommand::Add { paths }) => {
            let prefix = worktree_prefix(&repo, &directory)?;
            let paths = paths
                .iter()
                .map(|path| repo_relative(&prefix, os_bytes(path)?))
                .collect::<Result<Vec<_>>>()?;
            let root = repo
                .work_dir()
                .ok_or("this operation must be run in a work tree")?;
            let mut literal = Vec::with_capacity(paths.len());
            for path in &paths {
                match path.strip_suffix(b"/") {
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
            let paths = literal;
            repo.add(&paths)?;
        }
        Command::Workflow(WorkflowCommand::Commit(args)) => {
            let CommitArgs {
                signing,
                fixup,
                squash,
                messages,
                amend,
                no_edit,
                reset_author,
                allow_empty,
                quiet,
            } = *args;
            // Resolve every input before the library writes anything.
            // One clock reading so a defaulted author and committer agree.
            let now: i64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                .try_into()?;
            let committer = identity(&repo, "COMMITTER", now)?;
            // Like C Git's `-m`: paragraphs joined by a blank line, then the
            // default `whitespace` cleanup (stripspace without comments).
            let mut raw = Vec::new();
            for part in &messages {
                if !raw.is_empty() {
                    raw.push(b'\n');
                }
                raw.extend_from_slice(os_bytes(part)?);
                if raw.last() != Some(&b'\n') {
                    raw.push(b'\n');
                }
            }
            let message = if let Some(target) = fixup.as_deref().or(squash.as_deref()) {
                repo.commit_marker_message(os_bytes(target)?, squash.is_some(), &stripspace(&raw))?
            } else if messages.is_empty() && !amend {
                repo.integration_merge_message()?
                    .ok_or("commit requires -m outside a stopped merge")?
            } else {
                stripspace(&raw)
            };
            if message.is_empty() && (!amend || !no_edit || !messages.is_empty()) {
                return Err("aborting commit due to empty commit message".into());
            }
            let signing = signing.mode()?;
            let (outcome, message) = if amend {
                repo.amend_with_signing(
                    &AmendRequest {
                        message: (!messages.is_empty()).then_some(message),
                        author: reset_author
                            .then(|| identity(&repo, "AUTHOR", now))
                            .transpose()?,
                        committer,
                    },
                    signing,
                )?
            } else {
                let outcome = repo.commit_with_signing(
                    &CommitRequest {
                        message: message.clone(),
                        author: identity(&repo, "AUTHOR", now)?,
                        committer,
                        allow_empty,
                    },
                    signing,
                )?;
                (outcome, message)
            };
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
            }
        }
        Command::Metadata(_) | Command::RevList(_) | Command::SparseCheckout { .. } => {
            unreachable!("query command was handled above")
        }
        Command::ShowRef => {
            let references = repo.references()?;
            if references.is_empty() {
                return Ok(1);
            }
            for reference in references {
                write!(out, "{} ", reference.id)?;
                out.write_all(&reference.name)?;
                writeln!(out)?;
            }
        }
        Command::Workflow(WorkflowCommand::Refs {
            action:
                RefsCommand::Migrate {
                    ref_format,
                    dry_run,
                },
        }) => {
            repo.migrate_refs(ref_format.into(), dry_run)?;
        }
        Command::Status(args) => {
            let StatusArgs {
                porcelain,
                short: _,
                nul,
                no_renames,
                untracked_files,
                branch,
                ignored,
            } = *args;
            let version_two = match porcelain.as_deref() {
                Some("v2" | "2") => true,
                Some("v1" | "1") | None => false,
                Some(_) => return Err("unsupported status porcelain version".into()),
            };
            let untracked = match untracked_files.as_str() {
                "no" => UntrackedMode::None,
                "normal" => UntrackedMode::Normal,
                "all" => UntrackedMode::All,
                _ => return Err("untracked-files must be no, normal or all".into()),
            };
            let rename_threshold = if no_renames {
                None
            } else {
                repo.status_rename_threshold()?
            };
            let report = repo.status_report(rgit_core::StatusOptions {
                untracked,
                ignored,
                branch,
                rename_threshold,
            })?;
            porcelain_v2::write_status(out, report, version_two, nul)?;
        }
        Command::Diff(args) => {
            let DiffArgs {
                cached,
                name_only,
                name_status,
                quiet,
                exit_code,
                nul,
                revisions,
                paths,
                find_renames,
                no_renames,
                stat,
                ..
            } = *args;
            let source = match (cached, &revisions[..]) {
                (false, []) => DiffSource::IndexToWorktree,
                (true, []) => DiffSource::HeadToIndex,
                (true, [rev]) => DiffSource::TreeToIndex(os_bytes(rev)?),
                (false, [rev]) => DiffSource::TreeToWorktree(os_bytes(rev)?),
                (false, [left, right]) => DiffSource::Trees(os_bytes(left)?, os_bytes(right)?),
                _ => return Err("diff --cached accepts at most one revision".into()),
            };
            let paths = investigation::paths(&repo, &directory, &paths)?;
            use rgit_core::log_show::HistoryDiff;
            let style = if quiet || name_only || name_status {
                HistoryDiff::None
            } else if stat {
                HistoryDiff::Stat
            } else {
                HistoryDiff::Patch
            };
            let renames = if no_renames {
                None
            } else {
                find_renames.as_deref().map(rename_threshold).transpose()?
            };
            let (entries, diff) = repo.diff_with_options(source, &paths, style, renames)?;
            let different = !entries.is_empty();
            if !quiet {
                if name_only || name_status {
                    for entry in entries {
                        if name_status {
                            if let Some(rename) = &entry.rename {
                                write!(out, "R{:03}", rename.score)?;
                                out.write_all(&[if nul { 0 } else { b'\t' }])?;
                                write_quoted_path(out, &rename.from, nul, false)?;
                            } else {
                                out.write_all(&[entry.code])?;
                            }
                            out.write_all(&[if nul { 0 } else { b'\t' }])?;
                        }
                        write_entry_path(out, &entry.path, nul, false)?;
                    }
                } else {
                    pretty::diff(out, &diff)?;
                }
            }
            out.flush()?;
            return Ok(u8::from((quiet || exit_code) && different));
        }
        Command::LsFiles {
            stage,
            unmerged,
            nul,
        } => {
            for entry in repo.index_entries()? {
                if unmerged && entry.stage == 0 {
                    continue;
                }
                if stage || unmerged {
                    write!(out, "{:06o} {} {}\t", entry.mode, entry.id, entry.stage)?;
                }
                write_entry_path(out, &entry.path, nul, false)?;
            }
        }
        Command::LsTree {
            revision,
            name_only,
            nul,
            ..
        } => {
            for entry in repo.tree_entries(os_bytes(&revision)?)? {
                if !name_only {
                    let kind = if entry.mode == 0o160000 {
                        "commit"
                    } else {
                        "blob"
                    };
                    write!(out, "{:06o} {} {}\t", entry.mode, kind, entry.id)?;
                }
                write_entry_path(out, &entry.path, nul, false)?;
            }
        }
        Command::MergeBase {
            all,
            is_ancestor,
            left,
            right,
        } => {
            let (left, right) = (os_bytes(&left)?, os_bytes(&right)?);
            if is_ancestor {
                return Ok(u8::from(!repo.is_ancestor(
                    left,
                    right,
                    GraphLimits::default(),
                )?));
            }
            let bases = repo.merge_bases(left, right, GraphLimits::default())?;
            if bases.is_empty() {
                return Ok(1);
            }
            for id in bases.into_iter().take(if all { usize::MAX } else { 1 }) {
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

fn run_replay(
    out: &mut impl Write,
    repo: &Repository,
    kind: HistoryKind,
    args: ReplayArgs,
) -> Result<u8> {
    let request = integration_request(repo, &[])?;
    let result = if let Some(action) = args.recovery.action() {
        repo.recover_history(kind, action, &request)?
    } else {
        let revisions = args
            .revisions
            .iter()
            .map(|name| os_bytes(name).map(AsRef::as_ref))
            .collect::<Result<Vec<&[u8]>>>()?;
        repo.replay(kind, &revisions, &request)?
    };
    print_history(out, result)
}

fn print_history(out: &mut impl Write, outcome: HistoryOutcome) -> Result<u8> {
    let code = match outcome {
        HistoryOutcome::Complete => 0,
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

fn run_local(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    fn bytes(value: &Option<OsString>) -> Result<Option<&BStr>> {
        value.as_deref().map(os_bytes).transpose()
    }
    match command {
        Command::Branch(args) => {
            let BranchArgs {
                delete,
                force_delete,
                move_branch,
                name,
                start,
            } = args.as_ref();
            let repo = LocalRepository::discover(directory)?;
            let name = bytes(name)?;
            let start = bytes(start)?;
            if *delete || *force_delete {
                let name = name
                    .filter(|_| start.is_none())
                    .ok_or("branch deletion requires one name")?;
                repo.delete_branch(name, *force_delete)?;
            } else if *move_branch {
                match (name, start) {
                    (Some(old), Some(new)) => repo.rename_branch(Some(old), new)?,
                    (Some(new), None) => repo.rename_branch(None, new)?,
                    _ => return Err("branch rename requires a new name".into()),
                }
            } else if let Some(name) = name {
                repo.create_branch(name, start.map_or(b"HEAD".as_slice(), AsRef::as_ref))?;
            } else {
                for branch in repo.branches()? {
                    out.write_all(if branch.current { b"* " } else { b"  " })?;
                    out.write_all(&branch.name)?;
                    writeln!(out)?;
                }
            }
        }
        Command::Switch(args) => {
            let SwitchArgs {
                create,
                detach,
                target,
            } = args.as_ref();
            let repo = LocalRepository::discover(directory)?;
            let target = bytes(target)?.map(AsRef::as_ref);
            let request = if let Some(branch) = bytes(create)? {
                SwitchTarget::New {
                    name: branch,
                    start: target.unwrap_or(b"HEAD"),
                }
            } else if *detach {
                SwitchTarget::Detached(target.unwrap_or(b"HEAD"))
            } else {
                SwitchTarget::Existing(target.ok_or("switch requires a branch name")?)
            };
            repo.switch(request)?;
        }
        Command::Reset(args) => {
            let ResetArgs {
                soft,
                hard,
                revision,
                ..
            } = args.as_ref();
            let repo = LocalRepository::discover(directory)?;
            let mode = if *soft {
                ResetMode::Soft
            } else if *hard {
                ResetMode::Hard
            } else {
                ResetMode::Mixed
            };
            repo.reset(mode, os_bytes(revision)?)?;
        }
        Command::Worktree { command } => {
            let repo = LocalRepository::discover_tags(directory)?;
            match command {
                WorktreeCommand::Add {
                    branch,
                    detach,
                    path,
                    start,
                    ..
                } => {
                    let start = bytes(start)?.map(AsRef::as_ref);
                    let request = if let Some(branch) = bytes(branch)? {
                        WorktreeTarget::New { branch, start }
                    } else if *detach {
                        WorktreeTarget::Detached(start)
                    } else {
                        WorktreeTarget::Auto(start)
                    };
                    repo.add_worktree(&directory.join(path), request)?;
                }
                WorktreeCommand::List { porcelain, nul } => {
                    for worktree in repo.worktrees()? {
                        print_worktree(out, &worktree, *porcelain, *nul)?;
                    }
                }
                WorktreeCommand::Remove { force, path } => {
                    repo.remove_worktree(&directory.join(path), *force)?;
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
                WorktreeCommand::Prune(args) => {
                    let cutoff = args.expire.as_deref().map(worktree_cutoff).transpose()?;
                    for item in repo.prune_worktrees(cutoff, args.dry_run)? {
                        if args.verbose || args.dry_run {
                            out.write_all(b"Removing worktrees/")?;
                            out.write_all(&item.name)?;
                            writeln!(out, ": {}", item.reason)?;
                        }
                    }
                }
            }
        }
        _ => return Ok(None),
    }
    out.flush()?;
    Ok(Some(0))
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

fn print_worktree(
    out: &mut impl Write,
    entry: &Worktree,
    porcelain: bool,
    nul: bool,
) -> Result<()> {
    let path: &[u8] = os_bytes(entry.path.as_os_str())?;
    #[cfg(windows)]
    let path = path
        .strip_prefix(b"\\\\?\\")
        .unwrap_or(path)
        .iter()
        .map(|&b| if b == b'\\' { b'/' } else { b })
        .collect::<Vec<_>>();
    #[cfg(windows)]
    let path = path.as_slice();
    let id = entry
        .id
        .map(|id| id.to_hex())
        .transpose()
        .map_err(rgit_core::Error::from)?;
    if porcelain {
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
            out.write_all(
                id.as_deref()
                    .unwrap_or(b"0000000000000000000000000000000000000000"),
            )?;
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
        if entry.bare {
            out.write_all(b" (bare)")?;
        } else {
            out.write_all(b"  ")?;
            out.write_all(id.as_ref().map_or(b"0000000".as_slice(), |hex| &hex[..7]))?;
            if let Some(branch) = &entry.branch {
                out.write_all(b" [")?;
                out.write_all(branch.strip_prefix(b"refs/heads/").unwrap_or(branch))?;
                out.write_all(b"]")?;
            } else {
                out.write_all(b" (detached HEAD)")?;
            }
        }
        if entry.locked.is_some() {
            out.write_all(b" locked")?;
        }
        if entry.prunable {
            out.write_all(b" prunable")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// The `-C` directory relative to the worktree root, as `/`-separated bytes.
fn worktree_prefix(repo: &Repository, directory: &Path) -> Result<Vec<u8>> {
    let root = dunce::canonicalize(
        repo.work_dir()
            .ok_or("this operation must be run in a work tree")?,
    )?;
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
    let lookup = |field: &str, key: &str| -> Result<Option<Vec<u8>>> {
        match std::env::var_os(format!("GIT_{role}_{field}")) {
            Some(value) => Ok(Some(os_bytes(&value)?.to_vec())),
            None => Ok(repo.config_bytes(key)),
        }
    };
    let name = lookup("NAME", "user.name")?;
    let email = lookup("EMAIL", "user.email")?;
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
    let (seconds, offset_minutes) = match std::env::var(format!("GIT_{role}_DATE")) {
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

/// Accept Git's internal `[@]<seconds> <±hhmm>` and ISO 8601
/// `YYYY-MM-DD[T ]HH:MM:SS` with `Z`, `±HH:MM` or `±HHMM`.
fn parse_date(date: &str) -> Option<(i64, i32)> {
    let date = date.trim();
    let offset = |zone: &str| -> Option<i32> {
        if zone == "Z" {
            return Some(0);
        }
        let sign = match zone.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let digits: String = zone[1..].chars().filter(|c| *c != ':').collect();
        if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (hours, minutes) = (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        );
        (minutes < 60).then_some(sign * (hours * 60 + minutes))
    };
    let internal = date.strip_prefix('@').unwrap_or(date);
    if let Some((seconds, zone)) = internal.split_once(' ')
        && !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(seconds) = seconds.parse::<i64>()
    {
        return Some((seconds, offset(zone)?));
    }
    let bytes = date.as_bytes();
    if bytes.len() < 20 || !matches!(bytes[10], b'T' | b' ') {
        return None;
    }
    let number = |range: std::ops::Range<usize>| {
        let field = date.get(range)?;
        if !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse::<i64>().ok()
    };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let separators = [bytes[4], bytes[7], bytes[13], bytes[16]];
    if separators != [b'-', b'-', b':', b':']
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let zone = offset(&date[19..])?;
    // Days since the Unix epoch for a proleptic Gregorian date.
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let local = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some((local - i64::from(zone) * 60, zone))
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
) -> Result<()> {
    if nul {
        out.write_all(path)?;
        return Ok(());
    }
    let quote = path.iter().any(|&byte| {
        !(32..127).contains(&byte) || byte == b'"' || byte == b'\\' || (quote_space && byte == b' ')
    });
    if quote {
        out.write_all(b"\"")?;
    }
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
            0..=31 | 127..=255 => write!(out, "\\{byte:03o}")?,
            _ => out.write_all(&[byte])?,
        }
    }
    if quote {
        out.write_all(b"\"")?;
    }
    Ok(())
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

fn run_transport(command: &Command, dir: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    let code = match command {
        Command::Workflow(WorkflowCommand::LsRemote { remote }) => {
            let repo = match transport::TransportRepository::discover(dir) {
                Ok(repo) => Some(repo),
                Err(transport::Error::Store(error))
                    if matches!(*error, rgit_core::store::Error::NotRepository(_)) =>
                {
                    None
                }
                Err(error) => return Err(error.into()),
            };
            let refs =
                transport::ls_remote(repo.as_ref(), os_bytes(remote)?, &transport_options(dir)?)?;
            for reference in refs.refs {
                if let Some(id) = reference.id {
                    write!(out, "{id}\t")?;
                    out.write_all(&reference.name)?;
                    out.write_all(b"\n")?;
                }
                if let Some(id) = reference.peeled {
                    write!(out, "{id}\t")?;
                    out.write_all(&reference.name)?;
                    out.write_all(b"^{}\n")?;
                }
            }
            0
        }
        Command::Workflow(WorkflowCommand::Clone(args)) => {
            let CloneArgs {
                remote,
                target,
                bare,
                no_checkout,
                depth,
                single_branch,
                branch,
            } = args.as_ref();
            let raw = os_bytes(remote)?;
            let target = dir.join(match target {
                Some(path) => path.clone(),
                None => PathBuf::from(transport::clone_name(raw, *bare)?),
            });
            transport::clone_with(
                raw,
                &target,
                CloneOptions {
                    bare: *bare,
                    checkout: !*no_checkout,
                    depth: *depth,
                    single_branch: *single_branch,
                    branch: branch
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                },
                &transport_options(dir)?,
            )?;
            0
        }
        Command::Workflow(WorkflowCommand::Fetch(args)) => {
            let FetchArgs {
                remote,
                prune,
                tags,
                depth,
                unshallow,
            } = args.as_ref();
            let repo = transport::TransportRepository::discover(dir)?;
            let result = transport::fetch_with(
                &repo,
                os_bytes(remote)?,
                FetchOptions {
                    prune: *prune,
                    tags: *tags,
                    depth: *depth,
                    unshallow: *unshallow,
                },
                &transport_options(dir)?,
            )?;
            print_fetch(out, result)?;
            0
        }
        Command::Daily(daily::DailyCommand::Remote(args)) => match &args.command {
            Some(daily::RemoteCommand::Prune { name }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let names = transport::prune(&repo, os_bytes(name)?, &transport_options(dir)?)?;
                for name in names {
                    write_transport_line(out, b"pruned ", &name, b"")?;
                }
                0
            }
            Some(daily::RemoteCommand::Update { prune, names }) => {
                let repo = transport::TransportRepository::discover(dir)?;
                let options = transport_options(dir)?;
                let names = if names.is_empty() {
                    transport::remote_names(&repo)
                } else {
                    names
                        .iter()
                        .map(|name| os_bytes(name).map(|bytes| bytes.to_vec()))
                        .collect::<Result<Vec<_>>>()?
                };
                for name in names {
                    print_fetch(
                        out,
                        transport::fetch_with(
                            &repo,
                            &name,
                            FetchOptions {
                                prune: *prune,
                                ..FetchOptions::default()
                            },
                            &options,
                        )?,
                    )?;
                }
                0
            }
            _ => return Ok(None),
        },
        Command::Workflow(WorkflowCommand::Pull(args)) => {
            let PullArgs {
                ff_only,
                rebase,
                remote,
                branch,
                ..
            } = args.as_ref();
            let request = integration_request(&Repository::discover_integration(dir)?, &[])?;
            let repo = transport::TransportRepository::discover(dir)?;
            let policy = if *ff_only {
                PullPolicy::FastForwardOnly
            } else if *rebase {
                PullPolicy::Rebase
            } else {
                PullPolicy::Merge
            };
            let result = transport::pull(
                &repo,
                remote
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                branch
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                policy,
                &request,
                &transport_options(dir)?,
            )?;
            return print_history(out, result).map(Some);
        }
        Command::Workflow(WorkflowCommand::Push(args)) => {
            let PushArgs {
                remote,
                refspecs,
                force,
                force_with_lease,
                delete,
                tags,
            } = args.as_ref();
            let repo = transport::TransportRepository::discover(dir)?;
            if *delete && (remote.is_none() || refspecs.is_empty()) {
                return Err("push --delete requires a remote and at least one ref".into());
            }
            let mut mappings = Vec::with_capacity(refspecs.len());
            for argument in refspecs {
                let raw: &[u8] = os_bytes(argument)?;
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
            let result = transport::push_with(
                &repo,
                remote
                    .as_deref()
                    .map(os_bytes)
                    .transpose()?
                    .map(AsRef::as_ref),
                &mappings,
                PushOptions {
                    force: *force,
                    tags: *tags,
                    leases: &leases,
                },
                &transport_options(dir)?,
            )?;
            let mut failed = false;
            for (name, status) in result.refs {
                match status {
                    PushStatus::UpToDate => write_transport_line(out, b"up to date ", &name, b"")?,
                    PushStatus::Accepted => write_transport_line(out, b"ok ", &name, b"")?,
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
            write_tag_differences(out, &result.tags)?;
            if let Some(error) = result.tracking_error {
                failed = true;
                eprintln!(
                    "error: remote status received, but local tracking update failed: {error}"
                );
            }
            u8::from(failed)
        }
        _ => return Ok(None),
    };
    out.flush()?;
    Ok(Some(code))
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

fn transport_options(directory: &Path) -> Result<Options> {
    fn unicode(key: &str) -> Result<Option<String>> {
        match std::env::var(key) {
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
        std::env::var_os("RGIT_SSH_KEY"),
        std::env::var_os("RGIT_SSH_KNOWN_HOSTS"),
    ) {
        (Some(key), known) => {
            let known_hosts = known
                .map(PathBuf::from)
                .or_else(|| {
                    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                    std::env::var_os(home)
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
    Ok(Options {
        directory: Some(directory.to_owned()),
        http_credential,
        http_credential_origin: unicode("RGIT_HTTP_CREDENTIAL_ORIGIN")?,
        ssh_credential,
        ..Options::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_and_plumbing_arguments_parse_on_a_one_mebibyte_stack() -> io::Result<()> {
        check_parser_stack(1024 * 1024)
    }

    #[test]
    fn transport_and_plumbing_arguments_parse_on_a_half_mebibyte_stack() -> io::Result<()> {
        check_parser_stack(512 * 1024)
    }

    fn check_parser_stack(bytes: usize) -> io::Result<()> {
        let worker = std::thread::Builder::new().stack_size(bytes).spawn(|| {
            let clone = Cli::try_parse_from(["rgit", "clone", "--depth=2", "./source"]);
            assert!(matches!(
                clone.map(|cli| cli.command),
                Ok(Command::Workflow(WorkflowCommand::Clone(_)))
            ));
            let fetch = Cli::try_parse_from(["rgit", "fetch", "--prune"]);
            assert!(matches!(
                fetch.map(|cli| cli.command),
                Ok(Command::Workflow(WorkflowCommand::Fetch(_)))
            ));
            let push = Cli::try_parse_from(["rgit", "push", "--force-with-lease", "origin"]);
            assert!(matches!(
                push.map(|cli| cli.command),
                Ok(Command::Workflow(WorkflowCommand::Push(_)))
            ));
            for args in [
                &["rgit", "status", "--porcelain=v2", "-z"][..],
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
                &["rgit", "rev-parse", "--path-format=relative", "--git-dir"],
                &["rgit", "log", "--grep=topic", "--follow", "--", "path"][..],
                &["rgit", "rev-list", "--author=Name", "--all"],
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
                &["rgit", "merge-tree", "--write-tree", "left", "right"][..],
                &["rgit", "range-diff", "old...new"],
                &["rgit", "write-tree", "--missing-ok"],
                &["rgit", "read-tree", "-m", "-u", "base", "next"],
                &["rgit", "update-index", "--add", "--chmod=+x", "path"],
                &["rgit", "update-index", "-z", "--index-info"],
                &["rgit", "update-index", "--refresh"],
                &["rgit", "diff-tree", "-r", "--stdin"],
                &["rgit", "diff-tree", "--numstat", "--exit-code", "HEAD"],
                &["rgit", "diff-index", "--cached", "HEAD"],
                &["rgit", "diff-files", "--quiet"],
                &[
                    "rgit",
                    "check-ref-format",
                    "--normalize",
                    "refs/heads/topic",
                ],
            ] {
                assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
            }
        })?;
        assert!(worker.join().is_ok());
        Ok(())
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
}
