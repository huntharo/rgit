//! `rgit submodule`: argument parsing, presentation and the foreach launcher.
//! Repository operations live in `rgit-core`; only `foreach` starts a
//! process, through the audited launcher in `external_git.rs`.
use std::ffi::OsString;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Args, Subcommand};
use rgit_core::submodule::{ModuleUpdate, SubmoduleState};
use rgit_core::write::{SubmoduleAdd, SubmoduleUpdate};
use rgit_core::{Error, Repository};

use crate::{Result, os_bytes, repo_relative, worktree_prefix};

#[derive(Args)]
pub(crate) struct Recursion {
    #[arg(long, overrides_with = "no_recurse_submodules")]
    pub recurse_submodules: bool,
    #[arg(long, overrides_with = "recurse_submodules")]
    no_recurse_submodules: bool,
}

#[derive(Subcommand)]
pub(crate) enum Helper {
    GetDefaultRemote { path: OsString },
}

pub(crate) fn helper(action: &Helper, directory: &Path, out: &mut impl Write) -> Result<u8> {
    let repo = Repository::discover_queries(directory)?;
    match action {
        Helper::GetDefaultRemote { path } => {
            let prefix = worktree_prefix(&repo, directory)?;
            let path = repo_relative(&prefix, os_bytes(path)?)?;
            let path = path.strip_suffix(b"/").unwrap_or(&path);
            out.write_all(&repo.submodule_default_remote(path)?)?;
            writeln!(out)?;
        }
    }
    Ok(0)
}

#[derive(Args)]
pub(crate) struct SubmoduleArgs {
    /// Only print error messages.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Show the recorded gitlinks.
    #[arg(long)]
    cached: bool,
    #[command(subcommand)]
    action: Option<Submodule>,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum Submodule {
    /// List indexed gitlinks and their checked-out commits.
    Status(StatusArgs),
    /// Summarize commits between recorded and checked-out module tips.
    Summary {
        #[arg(long, conflicts_with = "files")]
        cached: bool,
        #[arg(long)]
        files: bool,
        #[arg(short = 'n', long = "summary-limit", allow_negative_numbers = true)]
        limit: Option<i32>,
        operands: Vec<OsString>,
        #[arg(last = true)]
        paths: Vec<OsString>,
    },
    /// Register indexed modules from `.gitmodules`.
    Init { paths: Vec<OsString> },
    /// Refresh registered URLs from `.gitmodules`.
    Sync {
        #[arg(long)]
        recursive: bool,
        paths: Vec<OsString>,
    },
    /// Change the declared URL and synchronize active checkouts.
    SetUrl { path: OsString, url: OsString },
    /// Change or clear the branch followed by update --remote.
    SetBranch {
        #[arg(short, long, required_unless_present = "default")]
        branch: Option<OsString>,
        #[arg(short, long, conflicts_with = "branch")]
        default: bool,
        path: OsString,
    },
    /// Clone a repository and record it as a module.
    Add(Box<AddModule>),
    /// Check out, merge or rebase the recorded commits.
    Update(Box<UpdateModules>),
    /// Move embedded Git directories into the superproject.
    Absorbgitdirs { paths: Vec<OsString> },
    /// Clear checkouts and unregister modules.
    Deinit {
        #[arg(short, long)]
        force: bool,
        #[arg(long, conflicts_with = "paths", required_unless_present = "paths")]
        all: bool,
        paths: Vec<OsString>,
    },
    /// Run a command in each checked-out module.
    Foreach(ForeachArgs),
}

#[derive(Args, Default)]
pub(crate) struct StatusArgs {
    #[arg(long)]
    cached: bool,
    #[arg(long)]
    recursive: bool,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub(crate) struct AddModule {
    #[arg(short = 'b', long)]
    branch: Option<OsString>,
    #[arg(long)]
    name: Option<OsString>,
    #[arg(short, long)]
    force: bool,
    #[arg(long)]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    reference: Option<PathBuf>,
    #[arg(long)]
    dissociate: bool,
    repository: OsString,
    path: Option<OsString>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("strategy").args(["checkout", "merge", "rebase"])))]
pub(crate) struct UpdateModules {
    #[arg(long)]
    init: bool,
    #[arg(long)]
    recursive: bool,
    #[arg(long)]
    remote: bool,
    #[arg(short = 'N', long)]
    no_fetch: bool,
    #[arg(long)]
    reference: Option<PathBuf>,
    #[arg(long)]
    dissociate: bool,
    #[arg(short, long)]
    force: bool,
    #[arg(long)]
    checkout: bool,
    #[arg(long)]
    merge: bool,
    #[arg(long)]
    rebase: bool,
    #[arg(long)]
    depth: Option<NonZeroU32>,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub(crate) struct ForeachArgs {
    #[arg(long)]
    recursive: bool,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

pub(crate) fn run(
    args: &SubmoduleArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_queries(directory)?;
    let prefix = worktree_prefix(&repo, directory)?;
    let paths = |paths: &[OsString]| -> Result<Vec<Vec<u8>>> {
        paths
            .iter()
            .map(|path| module_path(&repo, directory, path))
            .collect()
    };
    let report_sync = |synced: Vec<Vec<u8>>, out: &mut dyn Write| -> Result<u8> {
        if !args.quiet {
            for path in synced {
                out.write_all(b"Synchronizing submodule url for '")?;
                out.write_all(&display_path(&prefix, &path))?;
                out.write_all(b"'\n")?;
            }
        }
        Ok(0)
    };
    let mut sink = std::io::sink();
    let status_out: &mut dyn Write = if args.quiet { &mut sink } else { out };
    match &args.action {
        None => status(&repo, &prefix, false, args.cached, &[], status_out, err),
        Some(Submodule::Status(status_args)) => {
            let selected = paths(&status_args.paths)?;
            status(
                &repo,
                &prefix,
                status_args.recursive,
                args.cached || status_args.cached,
                &selected,
                status_out,
                err,
            )
        }
        Some(Submodule::Summary {
            cached,
            files,
            limit,
            operands,
            paths: specs,
        }) => {
            let mut operands = operands.as_slice();
            let mut rev = None;
            if !files && let Some((first, rest)) = operands.split_first() {
                let name = os_bytes(first)?;
                if repo.resolve(name).is_ok() {
                    rev = Some(name);
                    operands = rest;
                }
            }
            let mut selected = paths(operands)?;
            selected.extend(paths(specs)?);
            for row in repo.submodule_summary(
                rev,
                *cached || args.cached,
                *files,
                &selected,
                limit.and_then(|n| usize::try_from(n).ok()),
            )? {
                out.write_all(b"* ")?;
                out.write_all(&display_path(&prefix, &row.path))?;
                write!(out, " {}...{}", row.old, row.new)?;
                if row.count != 0 {
                    write!(out, " ({})", row.count)?;
                }
                writeln!(out, ":")?;
                for (side, subject) in row.subjects {
                    out.write_all(match side {
                        rgit_core::rev_list::Side::Left => b"  < ",
                        rgit_core::rev_list::Side::Right => b"  > ",
                    })?;
                    out.write_all(&subject)?;
                    writeln!(out)?;
                }
                writeln!(out)?;
            }
            Ok(0)
        }
        Some(Submodule::Init { paths: selected }) => {
            for module in repo.submodule_init(&paths(selected)?)? {
                if !args.quiet {
                    err.write_all(b"Submodule '")?;
                    err.write_all(&module.name)?;
                    err.write_all(b"' (")?;
                    err.write_all(&module.url)?;
                    err.write_all(b") registered for path '")?;
                    err.write_all(&display_path(&prefix, &module.path))?;
                    err.write_all(b"'\n")?;
                }
            }
            Ok(0)
        }
        Some(Submodule::Sync {
            recursive,
            paths: selected,
        }) => report_sync(repo.submodule_sync(&paths(selected)?, *recursive)?, out),
        Some(Submodule::SetUrl { path, url }) => report_sync(
            repo.submodule_set_url(&module_path(&repo, directory, path)?, os_bytes(url)?)?,
            out,
        ),
        Some(Submodule::SetBranch { path, branch, .. }) => {
            let branch = branch.as_deref().map(os_bytes).transpose()?;
            Ok(u8::from(!repo.submodule_set_branch(
                &module_path(&repo, directory, path)?,
                branch.map(AsRef::as_ref),
            )?))
        }
        Some(Submodule::Add(add)) => {
            let remote = os_bytes(&add.repository)?;
            let inferred;
            let path = if let Some(path) = add.path.as_deref() {
                path
            } else {
                inferred = rgit_core::transport::clone_name(remote, false)?;
                &inferred
            };
            repo.submodule_add(
                remote,
                &module_path(&repo, directory, path)?,
                SubmoduleAdd {
                    name: add
                        .name
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    branch: add
                        .branch
                        .as_deref()
                        .map(os_bytes)
                        .transpose()?
                        .map(AsRef::as_ref),
                    force: add.force,
                    depth: add.depth,
                    reference: add.reference.as_deref(),
                    dissociate: add.dissociate,
                },
                &crate::transport_options(directory, Some(overrides))?,
            )?;
            Ok(0)
        }
        Some(Submodule::Update(update)) => {
            let mode = if update.merge {
                Some(ModuleUpdate::Merge)
            } else if update.rebase {
                Some(ModuleUpdate::Rebase)
            } else if update.checkout {
                Some(ModuleUpdate::Checkout)
            } else {
                None
            };
            // Merge and rebase need an identity; checkout does not.
            let request = crate::integration_request(&repo, &[]).ok();
            let updated = repo.submodule_update(
                &paths(&update.paths)?,
                SubmoduleUpdate {
                    init: update.init,
                    recursive: update.recursive,
                    remote: update.remote,
                    force: update.force,
                    mode,
                    depth: update.depth,
                    reference: update.reference.as_deref(),
                    dissociate: update.dissociate,
                    no_fetch: update.no_fetch,
                    request: request.as_ref(),
                },
                &crate::transport_options(directory, Some(overrides))?,
            )?;
            if !args.quiet {
                for row in updated {
                    let verb: &[u8] = match row.action {
                        ModuleUpdate::Merge => b"merged in",
                        ModuleUpdate::Rebase => b"rebased into",
                        ModuleUpdate::Checkout | ModuleUpdate::None => b"checked out",
                    };
                    out.write_all(b"Submodule path '")?;
                    out.write_all(&display_path(&prefix, &row.path))?;
                    out.write_all(b"': ")?;
                    out.write_all(verb)?;
                    writeln!(out, " '{}'", row.id)?;
                }
            }
            Ok(0)
        }
        Some(Submodule::Absorbgitdirs { paths: selected }) => {
            repo.submodule_absorb_gitdirs(&paths(selected)?)?;
            Ok(0)
        }
        Some(Submodule::Deinit {
            force,
            all,
            paths: selected,
        }) => {
            repo.submodule_deinit(&paths(selected)?, *all, *force)?;
            Ok(0)
        }
        Some(Submodule::Foreach(foreach)) => {
            let toplevel = repo
                .work_dir()
                .ok_or("submodule foreach requires a work tree")?
                .to_path_buf();
            let mut context = Foreach {
                prefix: &prefix,
                quiet: args.quiet,
                recursive: foreach.recursive,
                command: &foreach.command,
                overrides,
            };
            context.visit(&repo, &toplevel, b"", out, err)
        }
    }
}

fn status(
    repo: &Repository,
    prefix: &[u8],
    recursive: bool,
    cached: bool,
    selected: &[Vec<u8>],
    out: &mut dyn Write,
    err: &mut impl Write,
) -> Result<u8> {
    let rows = repo.submodule_status_with(recursive, cached)?;
    let chosen = |path: &[u8]| {
        selected.is_empty()
            || selected.iter().any(|spec| {
                spec == b"."
                    || spec.as_slice() == path
                    || path
                        .strip_prefix(spec.as_slice())
                        .is_some_and(|rest| rest.starts_with(b"/"))
            })
    };
    for spec in selected {
        if !rows.iter().any(|row| {
            spec == b"."
                || row.path == *spec
                || row
                    .path
                    .strip_prefix(spec.as_slice())
                    .is_some_and(|rest| rest.starts_with(b"/"))
        }) {
            err.write_all(b"error: pathspec '")?;
            err.write_all(spec)?;
            err.write_all(b"' did not match any file(s) known to git\n")?;
            return Ok(1);
        }
    }
    for row in rows.into_iter().filter(|row| chosen(&row.path)) {
        let state = match row.state {
            SubmoduleState::Uninitialized => '-',
            SubmoduleState::Clean => ' ',
            SubmoduleState::Different => '+',
            SubmoduleState::Unmerged => 'U',
        };
        write!(out, "{state}{} ", row.id)?;
        out.write_all(&display_path(prefix, &row.path))?;
        if let Some(description) = row.description {
            out.write_all(b" (")?;
            out.write_all(&description)?;
            out.write_all(b")")?;
        }
        writeln!(out)?;
    }
    Ok(0)
}

struct Foreach<'a> {
    prefix: &'a [u8],
    quiet: bool,
    recursive: bool,
    command: &'a [OsString],
    overrides: &'a [OsString],
}

impl Foreach<'_> {
    /// Run the command in each populated module of `repo`, depth first.
    fn visit(
        &mut self,
        repo: &Repository,
        toplevel: &Path,
        parent: &[u8],
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<u8> {
        for module in repo.submodule_foreach()? {
            let full = if parent.is_empty() {
                module.path.clone()
            } else {
                [parent, b"/", &module.path].concat()
            };
            let display = display_path(self.prefix, &full);
            if !self.quiet {
                out.write_all(b"Entering '")?;
                out.write_all(&display)?;
                out.write_all(b"'\n")?;
            }
            out.flush()?;
            let vars = [
                ("name", crate::native_path(&module.name)?.into_os_string()),
                (
                    "sm_path",
                    crate::native_path(&module.path)?.into_os_string(),
                ),
                (
                    "displaypath",
                    crate::native_path(&display)?.into_os_string(),
                ),
                ("sha1", OsString::from(module.id.to_string())),
                ("toplevel", toplevel.as_os_str().to_owned()),
            ];
            let status = crate::external_git::submodule_command(
                &module.worktree,
                self.command,
                &vars,
                self.overrides,
            )?;
            if status != 0 {
                err.write_all(b"fatal: run_command returned non-zero status for ")?;
                err.write_all(&display)?;
                err.write_all(b"\n.\n")?;
                return Ok(128);
            }
            if self.recursive {
                let worktree: PathBuf = module.worktree.clone();
                let status = self.visit(&module.repo, &worktree, &full, out, err)?;
                if status != 0 {
                    err.write_all(
                        b"fatal: run_command returned non-zero status while recursing in the nested submodules of ",
                    )?;
                    err.write_all(&display)?;
                    err.write_all(b"\n.\n")?;
                    return Ok(status);
                }
            }
        }
        Ok(0)
    }
}

/// A path relative to the invocation directory, as Git's `displaypath`.
fn display_path(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return path.to_vec();
    }
    let from: Vec<&[u8]> = prefix.split(|&byte| byte == b'/').collect();
    let to: Vec<&[u8]> = path.split(|&byte| byte == b'/').collect();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts: Vec<&[u8]> = vec![b".."; from.len() - common];
    parts.extend(&to[common..]);
    if parts.is_empty() {
        return b".".to_vec();
    }
    parts.join(&b'/')
}

fn module_path(repo: &Repository, directory: &Path, path: &std::ffi::OsStr) -> Result<Vec<u8>> {
    let path = os_bytes(path)?;
    // Normalize Windows separators before validation so `a\..\b` cannot
    // pass as a single component.
    let normalized: Vec<u8> = if cfg!(windows) {
        path.iter()
            .map(|&byte| if byte == b'\\' { b'/' } else { byte })
            .collect()
    } else {
        path.to_vec()
    };
    if normalized
        .split(|&b| b == b'/')
        .any(|part| part == b".." || part.starts_with(b"-"))
    {
        return Err(Error::InvalidPath(path.to_vec()).into());
    }
    let prefix = worktree_prefix(repo, directory)?;
    let mut path = repo_relative(&prefix, rgit_core::BStr::new(&normalized))?;
    if path.last() == Some(&b'/') {
        path.pop();
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::display_path;

    #[test]
    fn display_paths_are_relative_to_the_invocation_directory() {
        assert_eq!(display_path(b"", b"d/mid"), b"d/mid");
        assert_eq!(display_path(b"d", b"d/mid"), b"mid");
        assert_eq!(display_path(b"d", b"d/mid/leaf"), b"mid/leaf");
        assert_eq!(display_path(b"x", b"d/mid"), b"../d/mid");
        assert_eq!(display_path(b"d/mid", b"d/mid"), b".");
    }
}
