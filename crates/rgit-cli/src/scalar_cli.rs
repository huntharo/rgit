//! Native `rgit scalar` CLI handler.
//!
//! Supports `clone`, `list`, `register`, `unregister`, `run`, `reconfigure`,
//! `diagnose`, `delete`, `version`, and `help`, plus leading `-C <dir>` and
//! `-c <key>=<value>` after `scalar`. Never invokes C Git or external OS
//! background schedulers (ADR-0007).

use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use rgit_core::{
    Repository,
    maintenance::{MaintenanceOptions, Task},
    transport::{self, CloneOptions},
    write::{
        LocalRepository, SparseAction, SparseOptions,
        scalar::{
            MaintenanceMode, apply_recommended_config, delete_enlistment, finalize_clone,
            list_enlistments, reconfigure_all_with_admission, reconfigure_one, register_enlistment,
            resolve_enlistment, unregister_enlistment,
        },
    },
};

use crate::{Result, diagnostics, external_git, native_path, os_bytes, transport_options};

#[derive(Args)]
#[command(about = "A tool for managing large Git repositories.")]
pub(crate) struct ScalarArgs {
    #[command(subcommand)]
    action: ScalarCommand,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum ScalarCommand {
    /// Clone a repository into a Scalar enlistment with cone sparse-checkout and monorepo settings.
    Clone(Box<ScalarCloneArgs>),
    /// List all registered Scalar enlistments.
    List(Box<ScalarListArgs>),
    /// Register an existing repository as a Scalar enlistment.
    Register(Box<ScalarRegisterArgs>),
    /// Unregister a Scalar enlistment from global configuration.
    Unregister(Box<ScalarUnregisterArgs>),
    /// Run a Scalar maintenance task on an enlistment.
    Run(Box<ScalarRunArgs>),
    /// Re-apply recommended Scalar configuration to one or all enlistments.
    Reconfigure(Box<ScalarReconfigureArgs>),
    /// Collect a diagnostic ZIP archive for an enlistment.
    Diagnose(Box<ScalarDiagnoseArgs>),
    /// Unregister and safely delete a Scalar enlistment directory.
    Delete(Box<ScalarDeleteArgs>),
    /// Print rgit / scalar version information.
    Version(Box<ScalarVersionArgs>),
    /// Print usage for rgit scalar.
    Help,
}

#[derive(Args)]
#[command(args_override_self = true)]
pub(crate) struct ScalarCloneArgs {
    #[command(flatten)]
    fetch: ScalarCloneFetch,
    #[command(flatten)]
    layout: ScalarCloneLayout,
}

#[derive(Args)]
#[group(skip)]
struct ScalarCloneFetch {
    /// Branch to checkout after clone.
    #[arg(short = 'b', long = "branch", value_name = "branch")]
    branch: Option<OsString>,
    /// Only fetch history for the checked-out branch.
    #[arg(long = "single-branch", overrides_with = "no_single_branch")]
    single_branch: bool,
    /// Fetch all branches (default).
    #[arg(long = "no-single-branch", overrides_with = "single_branch")]
    no_single_branch: bool,
    /// Fetch tags during clone (default).
    #[arg(long = "tags", overrides_with = "no_tags")]
    tags: bool,
    /// Do not fetch tags during clone.
    #[arg(long = "no-tags", overrides_with = "tags")]
    no_tags: bool,
}

#[derive(Args)]
#[group(skip)]
struct ScalarCloneLayout {
    /// Create repository inside `<enlistment>/src` (default).
    #[arg(long = "src", overrides_with = "no_src")]
    src: bool,
    /// Create repository directly inside `<enlistment>`.
    #[arg(long = "no-src", overrides_with = "src")]
    no_src: bool,
    /// Create a full working directory without cone sparse-checkout.
    #[arg(long = "full-clone", overrides_with = "no_full_clone")]
    full_clone: bool,
    /// Enable cone sparse-checkout (default).
    #[arg(long = "no-full-clone", overrides_with = "full_clone")]
    no_full_clone: bool,
    /// Configure `maintenance.repo` (`enabled`/`disabled` or bare `--maintenance`).
    #[arg(
        long = "maintenance",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "enabled",
        overrides_with = "no_maintenance"
    )]
    maintenance: Option<String>,
    /// Do not register `maintenance.repo`.
    #[arg(long = "no-maintenance", overrides_with = "maintenance")]
    no_maintenance: bool,
    /// Source repository URL or path.
    url: OsString,
    /// Target enlistment directory.
    enlistment: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ScalarListArgs {
    /// Unexpected positional arguments (rejected like `scalar list`).
    #[arg(hide = true)]
    extra: Vec<OsString>,
}

#[derive(Args)]
#[command(args_override_self = true)]
pub(crate) struct ScalarRegisterArgs {
    #[arg(
        long = "maintenance",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "enabled",
        overrides_with = "no_maintenance"
    )]
    maintenance: Option<String>,
    #[arg(long = "no-maintenance", overrides_with = "maintenance")]
    no_maintenance: bool,
    enlistment: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ScalarUnregisterArgs {
    enlistment: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ScalarRunArgs {
    /// Task name (`config`, `commit-graph`, `loose-objects`, `incremental-repack`,
    /// `pack-files`, `pack-refs`, `fetch`, `prefetch`, `all`).
    task: String,
    enlistment: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ReconfigureMaintenance {
    Enable,
    Enabled,
    Disable,
    Disabled,
    Keep,
}

impl From<ReconfigureMaintenance> for MaintenanceMode {
    fn from(mode: ReconfigureMaintenance) -> Self {
        match mode {
            ReconfigureMaintenance::Enable | ReconfigureMaintenance::Enabled => Self::Enable,
            ReconfigureMaintenance::Disable | ReconfigureMaintenance::Disabled => Self::Disable,
            ReconfigureMaintenance::Keep => Self::Keep,
        }
    }
}

#[derive(Args)]
#[command(args_override_self = true)]
pub(crate) struct ScalarReconfigureArgs {
    /// Reconfigure all registered enlistments.
    #[arg(short = 'a', long = "all", overrides_with = "no_all")]
    all: bool,
    #[arg(long = "no-all", overrides_with = "all")]
    no_all: bool,
    /// Adjust `maintenance.repo` registration (`enable`, `disable`, `keep`).
    #[arg(long = "maintenance", value_enum, overrides_with = "no_maintenance")]
    maintenance: Option<ReconfigureMaintenance>,
    #[arg(long = "no-maintenance", overrides_with = "maintenance")]
    no_maintenance: bool,
    enlistment: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ScalarDiagnoseArgs {
    enlistment: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ScalarDeleteArgs {
    enlistment: PathBuf,
}

#[derive(Args)]
pub(crate) struct ScalarVersionArgs {
    #[arg(short = 'v', long = "verbose")]
    _verbose: bool,
    #[arg(long = "build-options")]
    build_options: bool,
}

/// Lift leading `-C <dir>` and `-c <key>=<value>` placed immediately after
/// `scalar` onto the top-level invocation so Clap parses them uniformly with
/// top-level `rgit -C ... -c ... scalar ...`.
pub(crate) fn normalize(args: &mut Vec<OsString>, index: usize, start: &mut PathBuf) -> Result<()> {
    let cursor = index + 1;
    let mut lifted_configs: Vec<OsString> = Vec::new();
    let mut dir_changed = false;
    while let Some(arg) = args.get(cursor) {
        let raw = arg.as_encoded_bytes();
        if raw == b"-C" {
            let next = args
                .get(cursor + 1)
                .ok_or("no directory given for '-C' option")?
                .clone();
            let path = PathBuf::from(&next);
            if !path.as_os_str().is_empty() {
                let joined = dunce::canonicalize(start.join(path))?;
                if !joined.is_dir() {
                    return Err("cannot change to a non-directory".into());
                }
                *start = joined;
                dir_changed = true;
            }
            args.drain(cursor..cursor + 2);
        } else if let Some(rest) = raw.strip_prefix(b"-C") {
            let path = native_path(rest)?;
            if !path.as_os_str().is_empty() {
                let joined = dunce::canonicalize(start.join(path))?;
                if !joined.is_dir() {
                    return Err("cannot change to a non-directory".into());
                }
                *start = joined;
                dir_changed = true;
            }
            args.remove(cursor);
        } else if raw == b"-c" {
            let next = args
                .get(cursor + 1)
                .ok_or("-c expects a configuration string")?
                .clone();
            lifted_configs.push(next);
            args.drain(cursor..cursor + 2);
        } else if let Some(rest) = raw.strip_prefix(b"-c") {
            let value = native_path(rest)?.into_os_string();
            lifted_configs.push(value);
            args.remove(cursor);
        } else {
            break;
        }
    }
    if dir_changed {
        if let Some(pos) = args[..index].iter().position(|a| a == "-C")
            && pos + 1 < index
        {
            args[pos + 1] = start.clone().into_os_string();
        } else {
            args.splice(
                index..index,
                [OsString::from("-C"), start.clone().into_os_string()],
            );
            // Adjust insertion point for lifted -c entries below.
            let mut insert = Vec::with_capacity(lifted_configs.len() * 2);
            for cfg in lifted_configs {
                insert.push(OsString::from("-c"));
                insert.push(cfg);
            }
            if !insert.is_empty() {
                args.splice(index + 2..index + 2, insert);
            }
            return Ok(());
        }
    }
    let mut insert = Vec::with_capacity(lifted_configs.len() * 2);
    for cfg in lifted_configs {
        insert.push(OsString::from("-c"));
        insert.push(cfg);
    }
    if !insert.is_empty() {
        args.splice(index..index, insert);
    }
    Ok(())
}

fn parse_maintenance_flag(value: Option<&str>, no_flag: bool) -> Result<MaintenanceMode> {
    if no_flag {
        return Ok(MaintenanceMode::Disable);
    }
    match value {
        None => Ok(MaintenanceMode::Enable),
        Some(v)
            if v.eq_ignore_ascii_case("enabled")
                || v.eq_ignore_ascii_case("enable")
                || v.eq_ignore_ascii_case("true") =>
        {
            Ok(MaintenanceMode::Enable)
        }
        Some(v)
            if v.eq_ignore_ascii_case("disabled")
                || v.eq_ignore_ascii_case("disable")
                || v.eq_ignore_ascii_case("false") =>
        {
            Ok(MaintenanceMode::Disable)
        }
        Some(other) => Err(format!("invalid --maintenance value '{other}'").into()),
    }
}

pub(crate) fn run(
    args: &ScalarArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    match &args.action {
        ScalarCommand::Clone(clone_args) => run_clone(clone_args, directory, overrides, out, err),
        ScalarCommand::List(list_args) => {
            if !list_args.extra.is_empty() {
                diagnostic!("fatal: `scalar list` does not take arguments");
                return Ok(128);
            }
            let (entries, _) = list_enlistments(directory, overrides)?;
            for entry in entries {
                out.write_all(&entry)?;
                writeln!(out)?;
            }
            Ok(0)
        }
        ScalarCommand::Register(reg_args) => {
            let maintenance =
                parse_maintenance_flag(reg_args.maintenance.as_deref(), reg_args.no_maintenance)?;
            let target = reg_args
                .enlistment
                .as_deref()
                .map(|p| directory.join(p))
                .unwrap_or_else(|| directory.to_path_buf());
            let resolved = resolve_enlistment(&target)?;
            external_git::admit_repository(&resolved.worktree_root, overrides)?;
            let paths = register_enlistment(directory, &target, maintenance)?;
            writeln!(out, "{}", paths.worktree_root.display())?;
            Ok(0)
        }
        ScalarCommand::Unregister(unreg_args) => {
            let target = unreg_args
                .enlistment
                .as_deref()
                .map(|p| directory.join(p))
                .unwrap_or_else(|| directory.to_path_buf());
            let path = unregister_enlistment(directory, &target)?;
            writeln!(out, "{}", path.display())?;
            Ok(0)
        }
        ScalarCommand::Reconfigure(rec_args) => {
            if rec_args.all && rec_args.enlistment.is_some() {
                diagnostic!("error: --all cannot be combined with an enlistment path");
                return Ok(129);
            }
            let maintenance = if rec_args.no_maintenance {
                MaintenanceMode::Disable
            } else {
                rec_args
                    .maintenance
                    .map(MaintenanceMode::from)
                    .unwrap_or(MaintenanceMode::Keep)
            };
            if rec_args.all {
                let (report, _) =
                    reconfigure_all_with_admission(directory, overrides, maintenance, |wt| {
                        external_git::admit_repository(wt, overrides)
                            .map_err(|error| std::io::Error::other(error.to_string()).into())
                    })?;
                for stale in &report.pruned_stale {
                    writeln!(
                        err,
                        "warning: removed stale scalar.repo '{}'",
                        stale.display()
                    )?;
                }
                for (path, msg) in &report.failed {
                    writeln!(
                        err,
                        "warning: failed to reconfigure '{}': {msg}",
                        path.display()
                    )?;
                }
                Ok(if report.failed.is_empty() { 0 } else { 1 })
            } else {
                let target = rec_args
                    .enlistment
                    .as_deref()
                    .map(|p| directory.join(p))
                    .unwrap_or_else(|| directory.to_path_buf());
                let resolved = resolve_enlistment(&target)?;
                external_git::admit_repository(&resolved.worktree_root, overrides)?;
                reconfigure_one(directory, &target, maintenance)?;
                Ok(0)
            }
        }
        ScalarCommand::Diagnose(diag_args) => {
            let target = diag_args
                .enlistment
                .as_deref()
                .map(|p| directory.join(p))
                .unwrap_or_else(|| directory.to_path_buf());
            let paths = resolve_enlistment(&target)?;
            external_git::admit_repository(&paths.worktree_root, overrides)?;
            let output_dir = paths.enlistment_root.join(".scalarDiagnostics");
            let diag = diagnostics::Diagnose::for_scalar(output_dir);
            diagnostics::run(&paths.worktree_root, None, Some(&diag), out, err)
        }
        ScalarCommand::Delete(del_args) => {
            let target = directory.join(&del_args.enlistment);
            let cwd = crate::runner::current_dir()?;
            match delete_enlistment(directory, &cwd, &target) {
                Ok(removed) => {
                    writeln!(out, "{}", removed.display())?;
                    Ok(0)
                }
                Err(rgit_core::Error::UnsupportedCapability(msg))
                    if msg == "refusing to delete current working directory" =>
                {
                    writeln!(err, "error: {msg}")?;
                    Ok(1)
                }
                Err(error) => Err(error.into()),
            }
        }
        ScalarCommand::Run(run_args) => run_task(run_args, directory, overrides, out),
        ScalarCommand::Version(ver_args) => {
            writeln!(out, "rgit version {}", env!("CARGO_PKG_VERSION"))?;
            if ver_args.build_options {
                writeln!(out, "cpu: {}", std::env::consts::ARCH)?;
                writeln!(out, "sizeof-size_t: {}", std::mem::size_of::<usize>())?;
                writeln!(out, "default-ref-format: files\ndefault-hash: sha1")?;
            }
            Ok(0)
        }
        ScalarCommand::Help => {
            writeln!(
                out,
                "usage: rgit scalar [-C <directory>] [-c <key>=<value>] <command> [<options>]\n\n\
                 Commands:\n\
                 \tclone\n\
                 \tlist\n\
                 \tregister\n\
                 \tunregister\n\
                 \trun\n\
                 \treconfigure\n\
                 \tdelete\n\
                 \thelp\n\
                 \tversion\n\
                 \tdiagnose"
            )?;
            Ok(0)
        }
    }
}

fn run_clone(
    args: &ScalarCloneArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    _err: &mut impl Write,
) -> Result<u8> {
    let maintenance = parse_maintenance_flag(
        args.layout.maintenance.as_deref(),
        args.layout.no_maintenance,
    )?;
    let use_src = !args.layout.no_src;
    let raw_url = os_bytes(&args.layout.url)?;
    let enlistment_name = match &args.layout.enlistment {
        Some(path) => path.clone(),
        None => PathBuf::from(transport::clone_name_at(
            directory,
            raw_url.as_ref(),
            false,
        )?),
    };
    let enlistment_root = directory.join(&enlistment_name);
    if enlistment_root.exists() {
        return Err(format!("directory '{}' exists already", enlistment_name.display()).into());
    }

    let target_repo = if use_src {
        std::fs::create_dir(&enlistment_root)?;
        enlistment_root.join("src")
    } else {
        enlistment_root.clone()
    };

    // Respect configured/env default ref format so SHA-1/SHA-256 x files/reftable parity works.
    let ref_format = default_ref_format(directory, overrides)?;
    let clone_result = transport::clone_with_mode(
        raw_url.as_ref(),
        &target_repo,
        CloneOptions {
            bare: false,
            checkout: true,
            no_hardlinks: false,
            depth: None,
            cut: transport::ShallowCut::default(),
            single_branch: args.fetch.single_branch,
            filter: None,
            bundle_uri: None,
            ref_format,
            references: &[],
            dissociate: false,
            branch: args
                .fetch
                .branch
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref),
        },
        transport::CloneMode {
            single_branch: (!args.fetch.single_branch).then_some(false),
            ..Default::default()
        },
        &transport_options(directory, Some(overrides))?,
    );
    if let Err(error) = clone_result {
        if use_src {
            let _ = std::fs::remove_dir(&enlistment_root);
        }
        return Err(error.into());
    }

    if args.fetch.no_tags {
        let local = LocalRepository::discover_tags(&target_repo)?;
        for tag in local.tags(&[])? {
            let _ = local.delete_tag(&tag)?;
        }
    }

    if !args.layout.full_clone {
        let repo = Repository::discover_queries(&target_repo)?;
        if repo.resolve(rgit_core::BStr::new(b"HEAD")).is_ok() {
            repo.sparse_checkout_with_options(
                SparseAction::Init(Some(true)),
                SparseOptions {
                    sparse_index: Some(true),
                    skip_checks: false,
                },
            )?;
        }
    }

    let registered = finalize_clone(directory, &target_repo, args.fetch.no_tags, maintenance)?;
    writeln!(out, "{}", registered.display())?;
    Ok(0)
}

fn default_ref_format(
    directory: &Path,
    overrides: &[OsString],
) -> Result<rgit_core::write::RefFormat> {
    let settings = crate::external_git::settings(directory, None, overrides)?;
    let ref_env = rgit_core::environment::var_os("GIT_DEFAULT_REF_FORMAT");
    let configured = crate::external_git::setting(&settings, b"init", None, b"defaultrefformat")
        .and_then(|s| s.entry.value.as_deref());
    match ref_env
        .as_ref()
        .map(|v| v.as_encoded_bytes())
        .or(configured)
    {
        Some(b"reftable") => Ok(rgit_core::write::RefFormat::Reftable),
        Some(b"files") | None => Ok(rgit_core::write::RefFormat::Files),
        Some(other) => {
            Err(format!("unknown ref format '{}'", String::from_utf8_lossy(other)).into())
        }
    }
}

fn run_task(
    args: &ScalarRunArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let target = args
        .enlistment
        .as_deref()
        .map(|p| directory.join(p))
        .unwrap_or_else(|| directory.to_path_buf());
    let paths = resolve_enlistment(&target)?;
    external_git::admit_repository(&paths.worktree_root, overrides)?;
    let repo = rgit_core::maintenance::discover(&paths.worktree_root)?;
    let mut transport = transport_options(&paths.worktree_root, Some(overrides))?;
    transport.config_overrides = Some(overrides.to_vec());

    let run_maint = |tasks: &[Task]| -> Result<()> {
        repo.maintenance(&MaintenanceOptions { auto: false, tasks }, &transport)?;
        Ok(())
    };

    match args.task.as_str() {
        "config" => {
            apply_recommended_config(&paths.worktree_root, &[])?;
            writeln!(out, "{}", paths.worktree_root.display())?;
            Ok(0)
        }
        "commit-graph" => {
            run_maint(&[Task::CommitGraph])?;
            Ok(0)
        }
        "loose-objects" => {
            run_maint(&[Task::LooseObjects])?;
            Ok(0)
        }
        "pack-files" | "incremental-repack" => {
            run_maint(&[Task::IncrementalRepack])?;
            Ok(0)
        }
        "pack-refs" => {
            run_maint(&[Task::PackRefs])?;
            Ok(0)
        }
        "fetch" | "prefetch" => {
            run_maint(&[Task::Prefetch])?;
            Ok(0)
        }
        "all" => {
            apply_recommended_config(&paths.worktree_root, &[])?;
            writeln!(out, "{}", paths.worktree_root.display())?;
            run_maint(&[
                Task::CommitGraph,
                Task::Prefetch,
                Task::LooseObjects,
                Task::IncrementalRepack,
                Task::PackRefs,
            ])?;
            Ok(0)
        }
        unknown => {
            diagnostic!("error: no such task: '{unknown}'");
            diagnostic!(
                "usage: rgit scalar run <task> [<enlistment>]\n\
                 Tasks:\n\
                 \tconfig\n\
                 \tcommit-graph\n\
                 \tloose-objects\n\
                 \tincremental-repack\n\
                 \tpack-files\n\
                 \tpack-refs\n\
                 \tprefetch\n\
                 \tfetch\n\
                 \tall"
            );
            Ok(129)
        }
    }
}
