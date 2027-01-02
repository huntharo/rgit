//! Process leading options before clap sees subcommand-specific meanings of
//! -C and -c. Repository paths are relative to the final -C, in either order.
use clap::{Args, CommandFactory, Parser};
use rgit_core::store::config_stack::{self, Setting};

use crate::{Cli, Command, Result, external_git, native_path};
use rgit_core::store::discover::Selection;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(super) fn prepare(
    cwd: &Path,
    input: impl IntoIterator<Item = OsString>,
) -> Result<(Selection, Vec<OsString>)> {
    let usage = |message: String| crate::PathspecReport { message, code: 129 };
    let mut args = input.into_iter();
    let mut argv = vec![args.next().ok_or("missing program name")?];
    let mut start = dunce::canonicalize(cwd)?;
    let mut git = rgit_core::environment::var_os("GIT_DIR").map(PathBuf::from);
    let mut tree = rgit_core::environment::var_os("GIT_WORK_TREE").map(PathBuf::from);
    let mut attr_source = None;
    let mut changed = false;
    let mut bare = false;
    while let Some(arg) = args.next() {
        let raw = arg.as_encoded_bytes();
        if !raw.starts_with(b"-") {
            if changed {
                argv.extend(["-C".into(), start.clone().into_os_string()]);
            }
            if arg == "init" && bare {
                argv.extend([arg, "--bare".into()]);
                git = None;
            } else {
                argv.push(arg);
            }
            argv.extend(args);
            break;
        }
        if arg == "--no-optional-locks" {
            // Read-only operations never acquire optional index locks.
            continue;
        } else if arg == "--unsafe-disable-bomb-guard" {
            argv.extend(["-c".into(), "rgit.bombGuard=false".into()]);
            continue;
        } else if arg == "--bomb-guard-max-entries" {
            let value = args.next().ok_or_else(|| {
                usage("no value given for '--bomb-guard-max-entries' option".into())
            })?;
            let mut pair = OsString::from("rgit.bombGuardMaxEntries=");
            pair.push(value);
            argv.extend(["-c".into(), pair]);
            continue;
        } else if let Some(value) = raw.strip_prefix(b"--bomb-guard-max-entries=") {
            let mut pair = OsString::from("rgit.bombGuardMaxEntries=");
            pair.push(native_path(value)?);
            argv.extend(["-c".into(), pair]);
            continue;
        } else if arg == "--bomb-guard-max-write-bytes" {
            let value = args.next().ok_or_else(|| {
                usage("no value given for '--bomb-guard-max-write-bytes' option".into())
            })?;
            let mut pair = OsString::from("rgit.bombGuardMaxWriteBytes=");
            pair.push(value);
            argv.extend(["-c".into(), pair]);
            continue;
        } else if let Some(value) = raw.strip_prefix(b"--bomb-guard-max-write-bytes=") {
            let mut pair = OsString::from("rgit.bombGuardMaxWriteBytes=");
            pair.push(native_path(value)?);
            argv.extend(["-c".into(), pair]);
            continue;
        } else if arg == "--bare" {
            bare = true;
            git.get_or_insert_with(|| start.clone());
        } else if arg == "-c" {
            argv.push(arg);
            argv.push(
                args.next()
                    .ok_or_else(|| usage("-c expects a configuration string".into()))?,
            );
        } else if let Some(path) = raw.strip_prefix(b"-C") {
            let path = if path.is_empty() {
                PathBuf::from(
                    args.next()
                        .ok_or_else(|| usage("no directory given for '-C' option".into()))?,
                )
            } else {
                native_path(path)?
            };
            if !path.as_os_str().is_empty() {
                start = dunce::canonicalize(start.join(path))?;
                if !start.is_dir() {
                    return Err("cannot change to a non-directory".into());
                }
                changed = true;
            }
        } else if arg == "--git-dir" || arg == "--work-tree" {
            let path = Some(PathBuf::from(args.next().ok_or_else(|| {
                usage(format!(
                    "no directory given for '{}' option",
                    arg.to_string_lossy()
                ))
            })?));
            if arg == "--git-dir" {
                git = path
            } else {
                tree = path
            }
        } else if let Some(path) = raw.strip_prefix(b"--git-dir=") {
            git = Some(native_path(path)?);
        } else if let Some(path) = raw.strip_prefix(b"--work-tree=") {
            tree = Some(native_path(path)?);
        } else if arg == "--attr-source" {
            let value = args
                .next()
                .ok_or_else(|| usage("no tree-ish given for '--attr-source' option".into()))?;
            attr_source = Some(crate::os_bytes(&value)?.to_vec());
        } else if raw.starts_with(b"--attr-source=") {
            let value: &[u8] = crate::os_bytes(&arg)?.as_ref();
            attr_source = Some(value[b"--attr-source=".len()..].to_vec());
        } else if arg == "--config-env" || raw.starts_with(b"--config-env=") {
            let next;
            let pair = if let Some(pair) = raw.strip_prefix(b"--config-env=") {
                pair
            } else {
                next = args
                    .next()
                    .ok_or_else(|| usage("no config key given for --config-env".into()))?;
                next.as_encoded_bytes()
            };
            let at = pair
                .iter()
                .position(|b| *b == b'=')
                .ok_or("expected --config-env=key=variable")?;
            let name = std::str::from_utf8(&pair[at + 1..])?;
            if name.is_empty() || name.contains('=') {
                return Err("invalid environment variable".into());
            }
            let mut value = OsString::from(std::str::from_utf8(&pair[..=at])?);
            value.push(
                rgit_core::environment::var_os(name)
                    .ok_or_else(|| format!("missing environment variable '{name}'"))?,
            );
            argv.extend(["-c".into(), value]);
        } else if arg == "-v" || arg == "--version" {
            argv.push("version".into());
            argv.extend(args);
            break;
        } else if let Some(kind) = raw.strip_prefix(b"--list-cmds=") {
            if changed {
                argv.extend(["-C".into(), start.clone().into_os_string()]);
            }
            argv.extend(["list-cmds".into(), std::str::from_utf8(kind)?.into()]);
            break;
        } else {
            argv.push(arg)
        }
    }
    let mut resolve = true;
    let mut ceilings = Vec::new();
    if let Some(paths) = rgit_core::environment::var_os("GIT_CEILING_DIRECTORIES") {
        for path in env::split_paths(&paths) {
            if path.as_os_str().is_empty() {
                resolve = false
            } else if path.is_absolute() {
                if !resolve {
                    ceilings.push(path)
                } else if let Ok(path) = dunce::canonicalize(path) {
                    ceilings.push(path)
                }
            }
        }
    }
    let across_filesystems = match rgit_core::environment::var_os("GIT_DISCOVERY_ACROSS_FILESYSTEM")
        .as_deref()
        .map(|s| s.to_ascii_lowercase())
    {
        None => false,
        Some(v) => match v.as_encoded_bytes() {
            b"true" | b"yes" | b"on" => true,
            b"" | b"false" | b"no" | b"off" => false,
            value => std::str::from_utf8(value)?.parse::<i64>()? != 0,
        },
    };
    let work_tree = tree
        .map(|path| dunce::canonicalize(start.join(path)))
        .transpose()?;
    if git.as_deref() == Some(Path::new("")) {
        return Err("empty Git directory".into());
    }
    Ok((
        Selection {
            start,
            git_dir: git,
            work_tree,
            attr_source,
            ceilings,
            across_filesystems,
            query_layout: false,
        },
        argv,
    ))
}

#[derive(Args)]
pub struct ForEach {
    #[arg(long)]
    config: Option<String>,
    #[arg(long)]
    keep_going: bool,
    #[arg(trailing_var_arg = true)]
    args: Vec<OsString>,
}

pub fn for_each(
    args: &ForEach,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) -> Result<u8> {
    let key = args
        .config
        .as_deref()
        .ok_or("missing --config=<config>")?
        .as_bytes();
    config_stack::validate_key(key)?;
    let repo = external_git::discover(directory)?;
    let settings = external_git::settings(directory, repo.as_ref(), overrides)?;
    let mut code = 0;
    for setting in &settings {
        if !config_stack::matches_key(&setting.entry, key)? {
            continue;
        }
        let value = setting
            .entry
            .value
            .as_deref()
            .ok_or("missing repository path")?;
        let target = directory.join(config_stack::interpolate_path(
            value,
            config_stack::home().as_deref(),
        )?);
        let mut one = || -> Result<u8> {
            let start = dunce::canonicalize(&target)?;
            if args.args.is_empty() {
                return Ok(1);
            }
            let mut argv = vec![
                OsString::from("rgit"),
                "-C".into(),
                start.clone().into_os_string(),
            ];
            for option in overrides {
                argv.extend(["-c".into(), option.clone()]);
            }
            let command = argv.len();
            argv.extend_from_slice(&args.args);
            if argv[command] == "config" {
                crate::config_cli::normalize(&mut argv, command);
            }
            let cli = match Cli::try_parse_from(crate::normalize_args(argv)) {
                Ok(cli) => cli,
                Err(error) => {
                    crate::runner::print_error(&error, out)?;
                    return Ok(if error.use_stderr() { 129 } else { 0 });
                }
            };
            if matches!(&cli.command, Command::External(_))
                || matches!(&cli.command, Command::Metadata(meta) if meta.is_for_each_repo())
            {
                return Err("for-each-repo requires a non-recursive built-in command".into());
            }
            Selection {
                start: start.clone(),
                ..Default::default()
            }
            .run(|| {
                external_git::admit_repository(&start, overrides)?;
                crate::run(cli, out, err, None)
            })
        };
        let result = match one() {
            Ok(status) => status,
            Err(error) => {
                writeln!(err, "fatal: {}: {error}", target.display())?;
                128
            }
        };
        if result != 0 {
            if !args.keep_going {
                return Ok(result);
            }
            code = 1;
        }
    }
    Ok(code)
}

pub fn alias_name(setting: &Setting) -> Option<&[u8]> {
    let entry = &setting.entry;
    if entry.section.as_ref() != b"alias" {
        return None;
    }
    match &entry.subsection {
        None => Some(&entry.name),
        Some(name) if entry.name == b"command" => Some(name),
        _ => None,
    }
}

pub fn list_commands(
    kinds: &str,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl std::io::Write,
) -> Result<u8> {
    for kind in kinds.split(',') {
        match kind {
            "alias" => {
                let repo = external_git::discover(directory)?;
                for setting in external_git::settings(directory, repo.as_ref(), overrides)? {
                    if let Some(name) = alias_name(&setting) {
                        out.write_all(name)?;
                        writeln!(out)?;
                    }
                }
            }
            "builtins" | "main" | "help-all" => {
                let cli = Cli::command();
                let mut names: Vec<_> = cli
                    .get_subcommands()
                    .filter(|c| !c.is_hide_set())
                    .map(|c| c.get_name())
                    .collect();
                names.sort();
                for name in names {
                    if kind == "help-all" {
                        let about = cli.find_subcommand(name).and_then(|c| c.get_about());
                        writeln!(
                            out,
                            "{name:<24} {}",
                            about.map(|s| s.to_string()).unwrap_or_default()
                        )?;
                    } else {
                        writeln!(out, "{name}")?;
                    }
                }
            }
            "guides" => writeln!(
                out,
                "rgit guides\n   docs/compatibility.md    Commands, options and compatibility limits\n   docs/decisions/          Repository formats and write lifecycle\n   docs/formal-verification.md    Verification workflow"
            )?,
            "interfaces" => writeln!(
                out,
                "attributes\ncli\nhooks\nignore\nmailmap\nmodules\nrepository-layout\nrevisions"
            )?,
            "config" | "config-sections" => {
                let mut last = "";
                for key in CONFIG_KEYS {
                    if kind == "config-sections" {
                        if let Some((section, _)) = key.split_once('.')
                            && section != last
                        {
                            writeln!(out, "{section}")?;
                            last = section;
                        }
                    } else {
                        writeln!(out, "{key}")?;
                    }
                }
            }
            _ => return Err(format!("unsupported command listing type '{kind}'").into()),
        }
    }
    Ok(0)
}

// Restrict automatic execution to a unique built-in one edit away.
pub fn correction(name: &str, settings: &[Setting]) -> Option<String> {
    let mode = external_git::setting(settings, b"help", None, b"autocorrect")
        .and_then(|s| s.entry.value.as_deref())
        .unwrap_or_default();
    if mode.eq_ignore_ascii_case(b"never") {
        return None;
    }
    let cli = Cli::command();
    let mut candidates = cli
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| c.get_name())
        .filter(|c| near(name.as_bytes(), c.as_bytes()));
    let first = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let delay = std::str::from_utf8(mode)
        .ok()?
        .parse::<i32>()
        .unwrap_or_default();
    if matches!(
        mode.to_ascii_lowercase().as_slice(),
        b"immediate" | b"yes" | b"true" | b"on"
    ) || delay != 0
    {
        if delay > 0 {
            diagnostic!("Correcting '{name}' to '{first}' in {delay} tenths of a second.");
            std::thread::sleep(std::time::Duration::from_millis(delay as u64 * 100));
        }
        diagnostic!(
            "WARNING: '{name}' is not a Git command. Continuing under the assumption that you meant '{first}'."
        );
        Some(first.to_owned())
    } else {
        diagnostic!("The most similar command is\n\t{first}");
        None
    }
}

fn near(a: &[u8], b: &[u8]) -> bool {
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let n = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let (a, b) = (&a[n..], &b[n..]);
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Less => a == &b[1..],
        std::cmp::Ordering::Greater => &a[1..] == b,
        std::cmp::Ordering::Equal => {
            !a.is_empty()
                && (a[1..] == b[1..]
                    || (a.len() >= 2 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..]))
        }
    }
}

pub(super) fn unknown_option(globals: &[OsString]) -> bool {
    let mut args = globals.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-C" || arg == "-c" {
            args.next();
            continue;
        }
        if let Some(long) = arg.to_str().and_then(|s| s.strip_prefix("--"))
            && !Cli::command()
                .get_arguments()
                .any(|arg| arg.get_long() == Some(long))
        {
            return true;
        }
    }
    false
}

// Completion vocabulary for the supported repository and CLI settings.
pub(crate) const CONFIG_KEYS: &[&str] = &[
    "advice.addEmptyPathspec",
    "advice.detachedHead",
    "advice.statusHints",
    "alias.<name>.command",
    "am.keepCR",
    "attr.tree",
    "branch.<name>.merge",
    "branch.<name>.remote",
    "color.ui",
    "commit.gpgSign",
    "commitGraph.changedPaths",
    "core.attributesFile",
    "core.autocrlf",
    "core.bare",
    "core.commentChar",
    "core.commentString",
    "core.editor",
    "core.fileMode",
    "core.fsmonitor",
    "core.fsync",
    "core.fsyncMethod",
    "core.hooksPath",
    "core.ignoreCase",
    "core.logAllRefUpdates",
    "core.pager",
    "core.quotePath",
    "core.repositoryFormatVersion",
    "core.safecrlf",
    "core.sharedRepository",
    "core.sparseCheckout",
    "core.sparseCheckoutCone",
    "core.symlinks",
    "core.untrackedCache",
    "core.worktree",
    "diff.algorithm",
    "extensions.objectFormat",
    "extensions.partialClone",
    "extensions.preciousObjects",
    "extensions.refStorage",
    "extensions.relativeWorktrees",
    "extensions.worktreeConfig",
    "feature.manyFiles",
    "fetch.showForcedUpdates",
    "fetch.unpackLimit",
    "fetch.writeCommitGraph",
    "gc.auto",
    "help.autoCorrect",
    "include.path",
    "includeIf.<condition>.path",
    "index.skipHash",
    "index.sparse",
    "index.threads",
    "index.version",
    "init.defaultBranch",
    "init.defaultObjectFormat",
    "init.defaultRefFormat",
    "log.excludeDecoration",
    "maintenance.repo",
    "merge.renames",
    "merge.stat",
    "pack.threads",
    "pack.useBitmaps",
    "pack.windowMemory",
    "receive.autoGC",
    "remote.<name>.url",
    "repack.plannerMemoryLimit",
    "rgit.bombGuard",
    "rgit.bombGuardCheckFreeSpace",
    "rgit.bombGuardMaxEntries",
    "rgit.bombGuardMaxWriteBytes",
    "rgit.bombGuardMemoryLimit",
    "rgit.httpCongestionControl",
    "rgit.repackAutoBloatMinBytes",
    "rgit.repackPlanner",
    "safe.bareRepository",
    "safe.directory",
    "scalar.repo",
    "sequence.editor",
    "status.aheadBehind",
    "status.relativePaths",
    "user.email",
    "user.name",
];
