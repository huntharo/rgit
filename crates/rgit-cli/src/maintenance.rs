use std::{ffi::OsString, io::Write, path::Path};

use clap::{Args, Subcommand, ValueEnum};
use rgit_core::{
    Repository,
    maintenance::{
        CleanMode, CleanOptions, CommitGraphOptions, FsckOptions, GcOptions, MaintenanceOptions,
        Prune, RepackOptions, SplitStrategy, Task,
    },
};

use crate::{Command, Result, os_bytes, worktree_prefix, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum MaintenanceCommand {
    /// Pack loose references or compact the reftable stack.
    PackRefs(Box<PackRefs>),
    /// Resolve one revision or inspect repository paths.
    Repack(Box<Repack>),
    Gc(Box<Gc>),
    #[command(subcommand)]
    Maintenance(Box<Maintenance>),
    CommitGraph {
        #[command(subcommand)]
        action: CommitGraph,
    },
    Fsck(Box<Fsck>),
    Clean(Box<Clean>),
}

#[derive(Args)]
#[command(args_override_self = true)]
pub(crate) struct PackRefs {
    #[arg(long, overrides_with = "no_all")]
    all: bool,
    #[arg(long)]
    no_all: bool,
    #[arg(long, overrides_with = "no_auto")]
    auto: bool,
    #[arg(long)]
    no_auto: bool,
    #[arg(long, overrides_with = "no_prune")]
    prune: bool,
    #[arg(long)]
    no_prune: bool,
    #[arg(long, overrides_with = "no_include")]
    include: Vec<OsString>,
    #[arg(long)]
    no_include: bool,
    #[arg(long, overrides_with = "no_exclude")]
    exclude: Vec<OsString>,
    #[arg(long)]
    no_exclude: bool,
}

impl PackRefs {
    pub(crate) fn run(
        &self,
        repo: &Repository,
        directory: &Path,
        overrides: &[OsString],
    ) -> Result<u8> {
        let result = repo.pack_refs(
            &rgit_core::maintenance::PackRefsOptions {
                all: self.all,
                auto: self.auto,
                no_prune: self.no_prune,
                include: crate::metadata_cli::bytes(&self.include)?,
                exclude: crate::metadata_cli::bytes(&self.exclude)?,
            },
            directory,
            overrides,
        );
        if let Err(rgit_core::Error::Other(cause)) = &result
            && matches!(
                cause.downcast_ref(),
                Some(rgit_core::reftable::Error::EntryTooLarge)
            )
        {
            diagnostic!("error: {cause}");
            return Ok(255);
        }
        result?;
        Ok(0)
    }
}

#[derive(Args)]
pub(crate) struct Repack {
    #[command(flatten)]
    scope: RepackScope,
    #[command(flatten)]
    output: RepackOutput,
}

#[derive(Args)]
#[group(skip)]
struct RepackScope {
    #[arg(long)]
    drop_filtered: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    filter: Option<String>,
    #[arg(short = 'a')]
    all: bool,
    /// Unpack unreachable objects from retired packs (unsupported).
    #[arg(short = 'A', conflicts_with = "geometric")]
    all_unpack_unreachable: bool,
    #[arg(long, conflicts_with = "geometric")]
    cruft: bool,
    #[arg(long, value_name = "approxidate", requires = "cruft")]
    cruft_expiration: Option<String>,
    #[arg(short = 'g', long, conflicts_with = "all", value_parser = clap::value_parser!(u64).range(2..))]
    geometric: Option<u64>,
    #[arg(short)]
    delete: bool,
}

#[derive(Args)]
#[group(skip)]
struct RepackOutput {
    #[arg(short = 'm', long)]
    write_midx: bool,
    #[arg(short = 'q', long = "quiet")]
    _quiet: bool,
    #[arg(short = 'b', long = "write-bitmap-index")]
    write_bitmap: bool,
    /// Pack only objects stored in this repository, not its alternates.
    #[arg(short = 'l', long)]
    local: bool,
    /// Split output packs at the given byte size (optional k/m/g suffix).
    #[arg(long, value_name = "n")]
    max_pack_size: Option<String>,
    /// Exclude the named pack from repacking (may be repeated).
    #[arg(long = "keep-pack", value_name = "pack-name")]
    keep_packs: Vec<OsString>,
    /// Recompute all deltas from scratch without reusing existing packed delta records.
    #[arg(short = 'f', long = "no-reuse-delta")]
    no_reuse_delta: bool,
    /// Include pinned objects in repack output. Explicit --no-pack-kept-objects also disables stale pin recovery.
    #[arg(long, overrides_with = "no_pack_kept_objects")]
    pack_kept_objects: bool,
    #[arg(long, overrides_with = "pack_kept_objects")]
    no_pack_kept_objects: bool,
}

#[derive(Args)]
pub(crate) struct Gc {
    #[arg(long)]
    auto: bool,
    #[arg(long)]
    aggressive: bool,
    #[arg(long, value_name = "DATE", num_args = 0..=1, require_equals = true, default_missing_value = "2.weeks.ago")]
    prune: Option<OsString>,
    #[arg(long, conflicts_with = "prune")]
    no_prune: bool,
    #[arg(long, overrides_with = "no_cruft")]
    cruft: bool,
    #[arg(long, overrides_with = "cruft")]
    no_cruft: bool,
    #[arg(long, value_name = "approxidate")]
    cruft_expiration: Option<String>,
    #[arg(long)]
    keep_largest_pack: bool,
    #[arg(short = 'q', long = "quiet")]
    _quiet: bool,
    /// GC already runs in the foreground.
    #[arg(long = "no-detach")]
    _no_detach: bool,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum Maintenance {
    Run {
        #[arg(long = "quiet")]
        _quiet: bool,
        #[arg(long = "no-detach")]
        _no_detach: bool,
        #[arg(long)]
        auto: bool,
        #[arg(long = "task", value_enum)]
        tasks: Vec<MaintenanceTask>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum MaintenanceTask {
    Gc,
    CommitGraph,
    LooseObjects,
    IncrementalRepack,
    PackRefs,
    Prefetch,
}

impl From<MaintenanceTask> for Task {
    fn from(task: MaintenanceTask) -> Self {
        match task {
            MaintenanceTask::Gc => Self::Gc,
            MaintenanceTask::CommitGraph => Self::CommitGraph,
            MaintenanceTask::LooseObjects => Self::LooseObjects,
            MaintenanceTask::IncrementalRepack => Self::IncrementalRepack,
            MaintenanceTask::PackRefs => Self::PackRefs,
            MaintenanceTask::Prefetch => Self::Prefetch,
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum CommitGraph {
    Write(Box<CommitGraphWrite>),
    Verify {
        /// Verify only the tip layer of a split chain.
        #[arg(long)]
        shallow: bool,
        #[arg(long = "progress", overrides_with = "_no_progress")]
        _progress: bool,
        #[arg(long = "no-progress")]
        _no_progress: bool,
    },
}

#[derive(Args)]
pub(crate) struct CommitGraphWrite {
    #[arg(long)]
    reachable: bool,
    #[arg(long)]
    stdin_packs: bool,
    #[arg(long)]
    stdin_commits: bool,
    #[arg(long)]
    append: bool,
    #[arg(long, overrides_with = "no_changed_paths")]
    changed_paths: bool,
    #[arg(long, overrides_with = "changed_paths")]
    no_changed_paths: bool,
    /// Write a split chain: merge layers by default, or `no-merge` / `replace`.
    #[arg(long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "merge")]
    split: Option<SplitArg>,
    #[arg(long, value_name = "factor", requires = "split")]
    size_multiple: Option<u32>,
    #[arg(long, value_name = "n", requires = "split")]
    max_commits: Option<usize>,
    /// Accepted for compatibility; rgit reports no progress.
    #[arg(long = "progress", overrides_with = "_no_progress")]
    _progress: bool,
    #[arg(long = "no-progress")]
    _no_progress: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum SplitArg {
    #[value(hide = true)]
    Merge,
    NoMerge,
    Replace,
}

#[derive(Args)]
pub(crate) struct Fsck {
    #[command(flatten)]
    checks: FsckChecks,
    #[command(flatten)]
    output: FsckOutput,
}

#[derive(Args)]
#[group(skip)]
struct FsckChecks {
    #[arg(long)]
    strict: bool,
    #[arg(long, overrides_with = "no_full")]
    full: bool,
    #[arg(long, overrides_with = "full")]
    no_full: bool,
    #[arg(long)]
    connectivity_only: bool,
    #[arg(long, overrides_with = "no_dangling")]
    dangling: bool,
    #[arg(long, overrides_with = "dangling")]
    no_dangling: bool,
    #[arg(long)]
    unreachable: bool,
    #[arg(long)]
    no_reflogs: bool,
    #[arg(long)]
    lost_found: bool,
}

#[derive(Args)]
#[group(skip)]
struct FsckOutput {
    #[arg(long, overrides_with = "no_name_objects")]
    name_objects: bool,
    #[arg(long, overrides_with = "name_objects")]
    no_name_objects: bool,
    /// The index is always a reachability root; accepted for compatibility.
    #[arg(long = "cache")]
    _cache: bool,
    #[arg(long)]
    tags: bool,
    #[arg(long)]
    root: bool,
    #[arg(short, long)]
    verbose: bool,
    /// Accepted for compatibility; rgit reports no progress.
    #[arg(long = "progress", overrides_with = "_no_progress")]
    _progress: bool,
    #[arg(long = "no-progress")]
    _no_progress: bool,
}

#[derive(Args)]
pub(crate) struct Clean {
    #[arg(short = 'n', long, required_unless_present_any = ["force","interactive"])]
    dry_run: bool,
    #[arg(short, long)]
    interactive: bool,
    #[arg(short, long)]
    force: bool,
    #[arg(short = 'd')]
    directories: bool,
    #[arg(short = 'x', conflicts_with = "only_ignored")]
    include_ignored: bool,
    #[arg(short = 'X')]
    only_ignored: bool,
    #[arg(short = 'e', long)]
    exclude: Vec<OsString>,
    /// Report errors only, not the paths removed or selected.
    #[arg(short, long, overrides_with = "_no_quiet")]
    quiet: bool,
    #[arg(long = "no-quiet")]
    _no_quiet: bool,
}

fn fsck(repo: &Repository, args: &Fsck, out: &mut impl Write) -> Result<u8> {
    let report = repo.fsck(FsckOptions {
        strict: args.checks.strict,
        connectivity_only: args.checks.connectivity_only,
        dangling: !args.checks.no_dangling,
        unreachable: args.checks.unreachable,
        reflogs: !args.checks.no_reflogs,
        full: !args.checks.no_full,
        lost_found: args.checks.lost_found,
        name_objects: args.output.name_objects && !args.output.no_name_objects,
        tags: args.output.tags,
        root: args.output.root,
        verbose: args.output.verbose,
    })?;
    let named = |id| {
        report
            .name(id)
            .map(|name| [b" (".as_slice(), name, b")"].concat())
            .unwrap_or_default()
    };
    if args.output.verbose {
        let mut err = crate::runner::Stderr;
        writeln!(err, "Checking object directory")?;
        for (kind, id) in &report.checked {
            writeln!(err, "Checking {kind} {id}")?;
        }
        for file in &report.auxiliary {
            writeln!(err, "Verifying {file}")?;
        }
        writeln!(
            err,
            "Checking connectivity ({} objects)",
            report.checked.len()
        )?;
    }
    for id in &report.missing_taggers {
        writeln!(
            crate::runner::Stderr,
            "warning in tag {id}: missingTaggerEntry: invalid format - expected 'tagger' line"
        )?;
    }
    for (id, problem) in &report.tree_modes {
        use rgit_core::maintenance::TreeModeProblem;
        let (severity, message) = match problem {
            TreeModeProblem::ZeroPadded { strict } => (
                if *strict { "error" } else { "warning" },
                "zeroPaddedFilemode: contains zero-padded file modes",
            ),
            TreeModeProblem::Malformed => {
                // Git diagnoses parsing during both full checks and again
                // when walking connectivity.
                let mut err = crate::runner::Stderr;
                let malformed = "error: malformed mode in tree entry";
                if !args.checks.connectivity_only {
                    writeln!(err, "{malformed}")?;
                    writeln!(err, "error in tree {id}: broken links")?;
                    writeln!(err, "{malformed}")?;
                    writeln!(
                        err,
                        "error in tree {id}: badTree: cannot be parsed as a tree"
                    )?;
                }
                writeln!(err, "{malformed}")?;
                continue;
            }
            TreeModeProblem::BadFilemode => ("warning", "badFilemode: contains bad file modes"),
        };
        writeln!(crate::runner::Stderr, "{severity} in tree {id}: {message}")?;
    }
    for problem in &report.commit_dates {
        let severity = if problem.error { "error" } else { "warning" };
        writeln!(
            crate::runner::Stderr,
            "{severity} in commit {}: {}: invalid author/committer line - {}",
            problem.commit,
            problem.message_id,
            problem.detail
        )?;
    }
    for (kind, id, problem) in &report.gitmodules {
        let mut err = crate::runner::Stderr;
        let severity = if problem.error { "error" } else { "warning" };
        write!(err, "{severity} in {kind} {id}: {}: ", problem.id)?;
        err.write_all(&problem.message)?;
        writeln!(err)?;
    }
    for error in &report.errors {
        diagnostic!("error: {error}");
    }
    for tagged in &report.tagged {
        write!(out, "tagged {} {} (", tagged.kind, tagged.target)?;
        out.write_all(&tagged.name)?;
        writeln!(out, ") in {}", tagged.tag)?;
    }
    for id in &report.roots {
        writeln!(out, "root {id}")?;
    }
    for link in &report.broken {
        write!(
            out,
            "broken link from {:>7} {}",
            link.from.0.as_str(),
            link.from.1
        )?;
        out.write_all(&named(link.from.1))?;
        let kind = link.to.0.map_or("unknown", |kind| kind.as_str());
        write!(out, "\n              to {kind:>7} {}", link.to.1)?;
        out.write_all(&named(link.to.1))?;
        writeln!(out)?;
    }
    for (kind, id) in &report.missing {
        write!(
            out,
            "missing {} {id}",
            kind.map_or("unknown", |kind| kind.as_str())
        )?;
        out.write_all(&named(*id))?;
        writeln!(out)?;
    }
    for (kind, id) in &report.unreachable {
        writeln!(out, "unreachable {kind} {id}")?;
    }
    for (kind, id) in &report.dangling {
        writeln!(out, "dangling {kind} {id}")?;
    }
    Ok(report.status)
}

pub(crate) fn supported(command: &Command) -> bool {
    matches!(
        command,
        Command::Maintenance(_)
            | Command::Core(crate::CoreCommand::MergeBase(_) | crate::CoreCommand::RevList(_))
    )
}

pub(crate) fn run(
    command: &Command,
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::Maintenance(action) = command else {
        return Ok(None);
    };
    if matches!(
        action,
        MaintenanceCommand::Gc(_)
            | MaintenanceCommand::Repack(_)
            | MaintenanceCommand::Maintenance(_)
    ) {
        // Core callers use repository configuration. Honor user-wide opt-outs,
        // includes and command scope here as well, in Git precedence order.
        let settings = repo.config_stack(directory, None, true, overrides)?;
        let mut effective = overrides.to_vec();
        for key in ["gc.staleFetchKeepExpire", "gc.pruneExpire"] {
            for setting in settings.iter().rev() {
                if rgit_core::store::config_stack::matches_key(&setting.entry, key.as_bytes())? {
                    let value =
                        std::str::from_utf8(setting.entry.value.as_deref().unwrap_or_default())?;
                    effective.push(format!("{key}={value}").into());
                    break;
                }
            }
        }
        return rgit_core::with_config_overrides(&effective, || {
            run_action(action, repo, directory, overrides, out)
        })?;
    }
    run_action(action, repo, directory, overrides, out)
}

fn run_action(
    action: &MaintenanceCommand,
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let code = match action {
        MaintenanceCommand::PackRefs(args) => args.run(repo, directory, overrides)?,
        MaintenanceCommand::Repack(args) => {
            if args.scope.all_unpack_unreachable {
                return Err("repack -A is unsupported (unpacking unreachable objects)".into());
            }
            let all = args.scope.all;
            if args.scope.dry_run || args.scope.drop_filtered || args.scope.filter.is_some() {
                if !args.scope.drop_filtered
                    || !args.scope.dry_run
                    || !all
                    || args.scope.geometric.is_some()
                {
                    return Err("filtered repack requires -a --drop-filtered --dry-run".into());
                }
                if args.output.write_bitmap
                    || repo.config_bool("repack.writebitmaps")? == Some(true)
                {
                    return Err("--drop-filtered and --write-bitmap-index are incompatible".into());
                }
                let Some(rgit_core::rev_list::ObjectFilter::BlobLimit(limit)) = args
                    .scope
                    .filter
                    .as_deref()
                    .and_then(rgit_core::rev_list::ObjectFilter::parse)
                else {
                    return Err("--drop-filtered requires --filter=blob:limit=<n>".into());
                };
                for id in repo.preview_filtered_blobs(limit)? {
                    writeln!(out, "{id}")?;
                }
                return Ok(Some(0));
            }
            let max_pack_size = match args.output.max_pack_size.as_deref() {
                Some(raw) => Some(parse_pack_size_flag(raw)?),
                None => None,
            };
            let pack_kept_objects = if args.output.pack_kept_objects {
                Some(true)
            } else if args.output.no_pack_kept_objects {
                Some(false)
            } else {
                None
            };
            let keep_packs: Vec<Vec<u8>> = crate::metadata_cli::bytes(&args.output.keep_packs)?
                .into_iter()
                .map(|b| AsRef::<[u8]>::as_ref(&b).to_vec())
                .collect();
            let options = RepackOptions {
                all,
                delete: args.scope.delete,
                write_midx: args.output.write_midx,
                write_bitmap: args.output.write_bitmap,
                local: args.output.local,
                write_rev_index: None,
                max_pack_size,
                pack_kept_objects,
                no_reuse_delta: args.output.no_reuse_delta,
            };
            if args.scope.cruft {
                repo.repack_cruft_with_kept(
                    options,
                    args.scope.cruft_expiration.as_deref(),
                    &keep_packs,
                )?;
            } else if let Some(factor) = args.scope.geometric {
                repo.repack_geometric_with_kept(options, factor, &keep_packs)?;
            } else {
                repo.repack_with_kept(options, &keep_packs)?;
            }
            0
        }
        MaintenanceCommand::Gc(args) => {
            if args.no_cruft && args.cruft_expiration.is_some() {
                return Err("--cruft-expiration cannot be used with --no-cruft".into());
            }
            let prune = match (&args.prune, args.no_prune) {
                (_, true) => Prune::No,
                (Some(date), false) => Prune::Date(os_bytes(date)?.as_ref()),
                (None, false) => Prune::Configured,
            };
            let cruft = if args.cruft {
                Some(true)
            } else if args.no_cruft {
                Some(false)
            } else {
                None
            };
            repo.gc_with_options(GcOptions {
                auto: args.auto,
                aggressive: args.aggressive,
                prune,
                keep_largest_pack: args.keep_largest_pack,
                cruft,
                cruft_expiration: args.cruft_expiration.as_deref(),
            })?;
            0
        }
        MaintenanceCommand::Maintenance(action) => {
            let Maintenance::Run { auto, tasks, .. } = action.as_ref();
            let tasks = tasks.iter().copied().map(Task::from).collect::<Vec<_>>();
            let mut transport = crate::transport_options(directory, None)?;
            transport.config_overrides = Some(overrides.to_vec());
            repo.maintenance(
                &MaintenanceOptions {
                    auto: *auto,
                    tasks: &tasks,
                },
                &transport,
            )?;
            0
        }
        MaintenanceCommand::CommitGraph {
            action: CommitGraph::Write(args),
        } => {
            let mode_count = usize::from(args.reachable)
                + usize::from(args.stdin_packs)
                + usize::from(args.stdin_commits);
            if mode_count > 1 {
                return Err(
                    "use at most one of --reachable, --stdin-commits, or --stdin-packs".into(),
                );
            }
            let options = CommitGraphOptions {
                changed_paths: args.changed_paths && !args.no_changed_paths,
                split: args.split.map(|split| match split {
                    SplitArg::Merge => SplitStrategy::Merge,
                    SplitArg::NoMerge => SplitStrategy::NoMerge,
                    SplitArg::Replace => SplitStrategy::Replace,
                }),
                size_multiple: args.size_multiple,
                max_commits: args.max_commits,
                append: args.append,
            };
            let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
            let bloom_version = crate::external_git::setting(
                &settings,
                b"commitgraph",
                None,
                b"changedpathsversion",
            )
            .and_then(|s| s.entry.value.as_deref());
            if args.reachable {
                repo.write_commit_graph_with_config(&options, bloom_version)?;
            } else if args.stdin_packs {
                let lines = read_stdin_lines()?;
                repo.write_commit_graph_from_packs_with_config(&lines, &options, bloom_version)?;
            } else if args.stdin_commits {
                let lines = read_stdin_lines()?;
                repo.write_commit_graph_from_commits_with_config(&lines, &options, bloom_version)?;
            } else {
                repo.write_commit_graph_all_packs_with_config(&options, bloom_version)?;
            }
            0
        }
        MaintenanceCommand::CommitGraph {
            action: CommitGraph::Verify { shallow, .. },
        } => match if *shallow {
            repo.verify_commit_graph_shallow()
        } else {
            repo.verify_commit_graph()
        } {
            Ok(()) => 0,
            Err(error) => {
                diagnostic!("error: {error}");
                1
            }
        },
        MaintenanceCommand::Fsck(args) => fsck(repo, args, out)?,
        MaintenanceCommand::Clean(args) => {
            let prefix = worktree_prefix(repo, directory)?;
            let mode = if args.dry_run {
                CleanMode::DryRun
            } else {
                CleanMode::Remove
            };
            let paths = repo.clean_selected(
                &prefix,
                CleanOptions {
                    mode,
                    directories: args.directories,
                    include_ignored: args.include_ignored,
                    only_ignored: args.only_ignored,
                },
                &args
                    .exclude
                    .iter()
                    .map(|p| os_bytes(p).map(AsRef::as_ref))
                    .collect::<Result<Vec<_>>>()?,
                |paths| {
                    if args.interactive {
                        crate::interactive::clean(repo, paths, &prefix, out)
                    } else {
                        Ok(vec![true; paths.len()])
                    }
                },
            )?;
            // `-q` still removes (or selects) every path and surfaces errors.
            for path in paths.iter().filter(|_| !args.quiet) {
                out.write_all(if args.dry_run {
                    b"Would remove "
                } else {
                    b"Removing "
                })?;
                let relative = if prefix.is_empty() {
                    &path[..]
                } else {
                    &path[prefix.len() + 1..]
                };
                write_entry_path(out, relative, false, false)?;
            }
            0
        }
    };
    out.flush()?;
    Ok(Some(code))
}

fn parse_pack_size_flag(raw: &str) -> Result<u64> {
    const MIN_PACK_SIZE: u64 = 1024 * 1024;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid --max-pack-size: empty value".into());
    }
    let (digits, shift) = match trimmed.as_bytes().last() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 10u32),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 20u32),
        Some(b'g' | b'G') => (&trimmed[..trimmed.len() - 1], 30u32),
        _ => (trimmed, 0u32),
    };
    let base: u64 = digits
        .parse()
        .map_err(|_| format!("invalid --max-pack-size value '{raw}'"))?;
    let bytes = base
        .checked_mul(1u64 << shift)
        .ok_or_else(|| format!("--max-pack-size value '{raw}' overflows"))?;
    if bytes > 0 && bytes < MIN_PACK_SIZE {
        diagnostic!("warning: minimum pack size limit is 1 MiB");
        return Ok(MIN_PACK_SIZE);
    }
    Ok(bytes)
}

fn read_stdin_lines() -> Result<Vec<Vec<u8>>> {
    use std::io::BufRead;

    const MAX_LINES: usize = 1_000_000;
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    let mut lines = Vec::new();
    let mut total = 0usize;
    for entry in crate::runner::stdin().split(b'\n') {
        let line = entry?;
        total = total.saturating_add(line.len() + 1);
        if lines.len() >= MAX_LINES || total > MAX_BYTES {
            return Err("commit-graph stdin input exceeds limit".into());
        }
        lines.push(line);
    }
    Ok(lines)
}
