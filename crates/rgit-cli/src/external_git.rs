//! Audited launcher for explicit Git extensions. The repository never selects
//! the plugin search path or the shell executable.
use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use rgit_core::{
    Repository,
    store::{
        self,
        config_stack::{self, Setting},
    },
};

use crate::{Result, native_path, worktree_prefix};

pub fn discover(directory: &Path) -> Result<Option<Repository>> {
    match Repository::discover_history(directory) {
        Ok(repo) => Ok(Some(repo)),
        Err(rgit_core::Error::Store(error)) if matches!(*error, store::Error::NotRepository(_)) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn require_trust(repo: &Repository, settings: &[Setting]) -> Result<()> {
    if !repo.execution_trusted(&config_stack::safe_directories(settings)?)? {
        return Err("untrusted repository cannot supply executable Git configuration".into());
    }
    Ok(())
}

pub fn settings(
    directory: &Path,
    repo: Option<&Repository>,
    overrides: &[OsString],
) -> Result<Vec<Setting>> {
    Ok(match repo {
        Some(repo) => repo.config_stack(directory, None, true, overrides)?,
        None => config_stack::load(directory, None, None, true, overrides)?,
    })
}

pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && !matches!(name, b"." | b"..")
        && !name
            .iter()
            .any(|b| b.is_ascii_control() || b"/\\:".contains(b))
}

pub fn plugin(
    directory: &Path,
    repo: Option<&Repository>,
    name: &OsStr,
    args: &[OsString],
    overrides: &[OsString],
) -> Result<u8> {
    if !valid_name(name.as_encoded_bytes()) {
        return Err("invalid external Git command name".into());
    }
    for prefix in ["rgit-", "git-"] {
        let mut candidate = OsString::from(prefix);
        candidate.push(name);
        if let Some(program) = find(directory, &candidate) {
            let mut child = command(&program, directory)?;
            repository_env(&mut child, directory, repo, overrides, false)?;
            return Ok(exit_code(child.args(args).status()?));
        }
    }
    Err(format!("unknown Git command '{}'", name.to_string_lossy()).into())
}

pub fn shell_alias(
    directory: &Path,
    repo: Option<&Repository>,
    script: &[u8],
    args: &[OsString],
    overrides: &[OsString],
) -> Result<u8> {
    let mut child = shell(directory, script, args)?;
    repository_env(&mut child, directory, repo, overrides, true)?;
    Ok(exit_code(child.status()?))
}

fn shell(directory: &Path, script: &[u8], args: &[OsString]) -> Result<Command> {
    let shell = if cfg!(windows) {
        find(directory, OsStr::new("sh")).ok_or("Git shell commands require sh.exe on PATH")?
    } else {
        PathBuf::from("/bin/sh")
    };
    let mut child = command(&shell, directory)?;
    let mut script = script.to_vec();
    if !args.is_empty() {
        script.extend_from_slice(b" \"$@\"");
    }
    child
        .arg("-c")
        .arg(native_path(&script)?.into_os_string())
        .arg(shell)
        .args(args);
    Ok(child)
}

fn command(program: &Path, directory: &Path) -> io::Result<Command> {
    let mut child = Command::new(checked_program(program)?);
    child.current_dir(directory);
    Ok(child)
}

fn checked_program(program: &Path) -> io::Result<PathBuf> {
    let resolved = dunce::canonicalize(program)?;
    for candidate in [program, resolved.as_path()] {
        let name = candidate.file_name().unwrap_or_default().as_encoded_bytes();
        if name.eq_ignore_ascii_case(b"git") || name.eq_ignore_ascii_case(b"git.exe") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "C Git is not an extension program",
            ));
        }
    }
    if !executable(&resolved) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Git extension is not executable",
        ));
    }
    Ok(resolved)
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn search_path(directory: &Path) -> Vec<PathBuf> {
    env::var_os("GIT_EXEC_PATH")
        .into_iter()
        .map(PathBuf::from)
        .chain(
            env::var_os("PATH")
                .iter()
                .flat_map(env::split_paths)
                .collect::<Vec<_>>(),
        )
        .map(|path| directory.join(path))
        .collect()
}

fn find(directory: &Path, name: &OsStr) -> Option<PathBuf> {
    search_path(directory).into_iter().find_map(|dir| {
        let mut path = dir.join(name);
        if cfg!(windows) {
            path.as_mut_os_string().push(".exe");
        }
        executable(&path).then_some(path)
    })
}

fn hook_prefix(repo: &Repository, directory: &Path) -> Result<Vec<u8>> {
    let mut prefix = worktree_prefix(repo, directory)?;
    if !prefix.is_empty() {
        prefix.push(b'/');
    }
    Ok(prefix)
}

fn repository_env(
    child: &mut Command,
    directory: &Path,
    repo: Option<&Repository>,
    overrides: &[OsString],
    at_root: bool,
) -> Result<()> {
    let search = search_path(directory);
    if !search.is_empty() {
        child.env("PATH", env::join_paths(&search)?);
    }
    if let Some(exec) = env::var_os("GIT_EXEC_PATH") {
        child.env("GIT_EXEC_PATH", directory.join(exec));
    } else if let Some(dir) = env::current_exe()?.parent() {
        child.env("GIT_EXEC_PATH", dir);
    }
    if let Some(repo) = repo {
        if at_root {
            child.current_dir(repo.work_dir().unwrap_or_else(|| repo.git_dir()));
        }
        child.env("GIT_DIR", repo.git_dir());
        let index = env::var_os("GIT_INDEX_FILE").map_or_else(
            || repo.git_dir().join("index"),
            |index| directory.join(index),
        );
        child.env("GIT_INDEX_FILE", index);
        if let Some(worktree) = repo.work_dir() {
            child.env("GIT_WORK_TREE", worktree);
            child.env("GIT_PREFIX", native_path(&hook_prefix(repo, directory)?)?);
        } else {
            child.env_remove("GIT_WORK_TREE").env("GIT_PREFIX", "");
        }
    }
    if !overrides.is_empty() {
        child.env(
            "GIT_CONFIG_PARAMETERS",
            native_path(&export_parameters(overrides))?,
        );
    }
    Ok(())
}

fn export_parameters(overrides: &[OsString]) -> Vec<u8> {
    let mut parameters = env::var_os("GIT_CONFIG_PARAMETERS")
        .map_or_else(Vec::new, |value| value.as_encoded_bytes().to_vec());
    for arg in overrides {
        if !parameters.is_empty() {
            parameters.push(b' ');
        }
        parameters.push(b'\'');
        for &b in arg.as_encoded_bytes() {
            if matches!(b, b'\'' | b'!') {
                parameters.extend_from_slice(&[b'\'', b'\\', b, b'\'']);
            } else {
                parameters.push(b);
            }
        }
        parameters.push(b'\'');
    }
    parameters
}

fn exit_code(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return code as u8;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return (128 + signal) as u8;
        }
    }
    128
}

pub fn alias_words(bytes: &[u8]) -> Result<Vec<OsString>> {
    let mut bytes = bytes.iter().copied();
    let mut words = Vec::new();
    let mut word = Vec::new();
    let mut quote = None;
    let mut started = false;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if quote != Some(b'\'') => {
                word.push(bytes.next().ok_or("unfinished alias escape")?)
            }
            b'\'' | b'"' if quote.is_none() => quote = Some(byte),
            byte if Some(byte) == quote => quote = None,
            byte if quote.is_none() && byte.is_ascii_whitespace() => {
                if started {
                    words.push(native_path(&word)?.into_os_string());
                    word.clear();
                    started = false;
                }
                continue;
            }
            byte => word.push(byte),
        }
        started = true;
    }
    if quote.is_some() {
        return Err("unfinished alias quotation".into());
    }
    if started {
        words.push(native_path(&word)?.into_os_string());
    }
    if words.is_empty() {
        return Err("empty command alias".into());
    }
    Ok(words)
}

pub struct CredentialLauncher {
    pub directory: PathBuf,
}

impl rgit_core::transport::CredentialRunner for CredentialLauncher {
    fn run(
        &self,
        helper: &[u8],
        operation: rgit_core::transport::CredentialOperation,
        input: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        credential_command(&self.directory, helper, operation, input)
            .map_err(|error| io::Error::other(error.to_string()))
    }
}

fn credential_command(
    directory: &Path,
    helper: &[u8],
    operation: rgit_core::transport::CredentialOperation,
    input: &[u8],
) -> Result<Option<Vec<u8>>> {
    use rgit_core::transport::CREDENTIAL_LIMIT;
    use std::{
        io::{Read, Write},
        process::Stdio,
    };

    let mut child = if let Some(script) = helper.strip_prefix(b"!") {
        shell(directory, script, &[operation.as_str().into()])?
    } else {
        let words = alias_words(helper)?;
        let mut args = words.iter();
        let first = args.next().ok_or("missing credential helper")?;
        let program = if Path::new(first).is_absolute() {
            PathBuf::from(first)
        } else {
            if !valid_name(first.as_encoded_bytes()) || first.as_encoded_bytes().starts_with(b"-") {
                return Err("invalid credential helper name".into());
            }
            let mut helper_name = OsString::from("git-credential-");
            helper_name.push(first);
            let Some(program) = find(directory, &helper_name) else {
                return Ok(None);
            };
            program
        };
        let mut command = command(&program, directory)?;
        command.args(args).arg(operation.as_str());
        command
    };
    child.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut process = child.spawn()?;
    let Some((mut stdin, stdout)) = process.stdin.take().zip(process.stdout.take()) else {
        let _ = process.kill();
        process.wait()?;
        return Err("credential pipes unavailable".into());
    };
    let (wrote, read, status) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let mut output = Vec::new();
        let read = stdout
            .take(CREDENTIAL_LIMIT as u64 + 1)
            .read_to_end(&mut output);
        let read = read.and_then(|_| {
            if output.len() > CREDENTIAL_LIMIT {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "credential helper output too large",
                ))
            } else {
                Ok(output)
            }
        });
        if read.is_err() {
            let _ = process.kill();
        }
        (writer.join(), read, process.wait())
    });
    let bytes = read?;
    if !status?.success() {
        return Ok(None);
    }
    if let Err(error) = wrote.map_err(|_| "credential writer failed")?
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(Some(bytes))
}

pub struct Hooks {
    paths: std::collections::BTreeMap<&'static str, PathBuf>,
    directory: PathBuf,
    cwd: PathBuf,
    gitdir: PathBuf,
    prefix: Vec<u8>,
    standard_gitdir: bool,
    overrides: Vec<OsString>,
}

impl Hooks {
    pub fn new(
        repo: &Repository,
        directory: &Path,
        overrides: &[OsString],
        names: &[rgit_core::write::Hook],
    ) -> Result<Self> {
        let settings = settings(directory, Some(repo), overrides)?;
        let cwd = repo.work_dir().unwrap_or_else(|| repo.git_dir());
        let configured = settings.iter().rev().find(|setting| {
            let entry = &setting.entry;
            entry.section.as_ref() == b"core"
                && entry.subsection.is_none()
                && entry.name == b"hookspath"
        });
        if configured.is_some_and(|setting| !setting.protected()) {
            require_trust(repo, &settings)?;
        }
        let base = if let Some(setting) = configured {
            let path = setting
                .entry
                .value
                .as_deref()
                .ok_or("core.hooksPath requires a value")?;
            cwd.join(config_stack::interpolate_path(
                path,
                config_stack::home().as_deref(),
            )?)
        } else {
            repo.common_dir().join("hooks")
        };
        let mut paths = std::collections::BTreeMap::new();
        for hook in names {
            let path = base.join(hook.name());
            if executable(&path) {
                paths.insert(hook.name(), path);
            }
            #[cfg(windows)]
            {
                let path = base.join(format!("{}.exe", hook.name()));
                if executable(&path) {
                    paths.insert(hook.name(), path);
                }
            }
        }
        if !paths.is_empty() {
            require_trust(repo, &settings)?;
        }
        Ok(Self {
            paths,
            directory: directory.to_owned(),
            cwd: cwd.to_owned(),
            gitdir: repo.git_dir().to_owned(),
            prefix: if repo.work_dir().is_some() {
                hook_prefix(repo, directory)?
            } else {
                Vec::new()
            },
            standard_gitdir: repo
                .work_dir()
                .is_some_and(|root| repo.git_dir() == root.join(".git")),
            overrides: overrides.to_vec(),
        })
    }

    pub fn any(&self) -> bool {
        !self.paths.is_empty()
    }

    fn invoke(
        &self,
        hook: rgit_core::write::Hook,
        call: rgit_core::write::HookCall<'_>,
    ) -> Result<u8> {
        use std::{io::Write, process::Stdio};
        let Some(path) = self.paths.get(hook.name()) else {
            return Ok(0);
        };
        let mut child = command(path, &self.cwd)?;
        child.env("GIT_PREFIX", native_path(&self.prefix)?);
        if !self.standard_gitdir {
            child.env("GIT_DIR", &self.gitdir);
        }
        if let Some(index) = call.index {
            child.env("GIT_INDEX_FILE", index);
        } else if call.no_editor {
            child.env(
                "GIT_INDEX_FILE",
                if self.standard_gitdir {
                    PathBuf::from(".git/index")
                } else {
                    self.gitdir.join("index")
                },
            );
        } else if let Some(index) = env::var_os("GIT_INDEX_FILE") {
            child.env("GIT_INDEX_FILE", self.directory.join(index));
        }
        if call.no_editor {
            child.env("GIT_EDITOR", ":");
        }
        if !self.overrides.is_empty() {
            child.env(
                "GIT_CONFIG_PARAMETERS",
                native_path(&export_parameters(&self.overrides))?,
            );
        }
        for arg in call.args {
            child.arg(native_path(arg)?);
        }
        if call.input.is_empty() {
            return Ok(exit_code(child.stdin(Stdio::null()).status()?));
        }
        let mut process = child.stdin(Stdio::piped()).spawn()?;
        let wrote = process
            .stdin
            .take()
            .map(|mut pipe| pipe.write_all(call.input));
        let status = process.wait()?;
        if let Some(Err(error)) = wrote
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
        Ok(exit_code(status))
    }
}

impl rgit_core::write::HookRunner for Hooks {
    fn enabled(&self, hook: rgit_core::write::Hook) -> bool {
        self.paths.contains_key(hook.name())
    }

    fn run(
        &self,
        hook: rgit_core::write::Hook,
        call: rgit_core::write::HookCall<'_>,
    ) -> std::result::Result<u8, rgit_core::Error> {
        self.invoke(hook, call)
            .map_err(|error| io::Error::other(error.to_string()).into())
    }
}

pub struct PrePush {
    pub directory: PathBuf,
    pub overrides: Vec<OsString>,
}

impl rgit_core::transport::PrePush for PrePush {
    fn run(
        &self,
        repo: &Repository,
        name: &[u8],
        url: &[u8],
        input: &[u8],
    ) -> std::result::Result<(), rgit_core::transport::Error> {
        use rgit_core::write::{Hook, HookCall};
        let hooks = Hooks::new(repo, &self.directory, &self.overrides, &[Hook::PrePush])
            .map_err(|error| io::Error::other(error.to_string()))?;
        let args = [name, url];
        let mut call = HookCall::new(&args);
        call.input = input;
        if hooks
            .invoke(Hook::PrePush, call)
            .map_err(|error| io::Error::other(error.to_string()))?
            != 0
        {
            return Err(rgit_core::transport::Error::Protocol(
                "pre-push hook declined the operation",
            ));
        }
        Ok(())
    }
}

pub(crate) struct FilterLauncher {
    pub(crate) overrides: Vec<OsString>,
}

impl rgit_core::filter::Launcher for FilterLauncher {
    fn start(
        &self,
        repo: &store::Repository,
        script: &[u8],
    ) -> io::Result<Box<dyn rgit_core::filter::Session>> {
        let process = self.filter_command(repo, script, None)?.spawn()?;
        Ok(Box::new(FilterProcess::new(process)?))
    }

    fn run(
        &self,
        repo: &store::Repository,
        script: &[u8],
        path: &[u8],
        input: &[u8],
    ) -> io::Result<Vec<u8>> {
        use std::io::{Read, Write};

        let process = self.filter_command(repo, script, Some(path))?.spawn()?;
        let mut process = FilterProcess::new(process)?;
        let stdin = process
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("filter stdin unavailable"))?;
        let stdout = process
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("filter stdout unavailable"))?;
        let mut output = Vec::new();
        let limit = rgit_core::filter::OUTPUT_LIMIT;
        std::thread::scope(|scope| {
            let writer = std::thread::Builder::new().spawn_scoped(scope, move || {
                let mut stdin = stdin;
                stdin.write_all(input)
            })?;
            let read = stdout.take(limit as u64 + 1).read_to_end(&mut output);
            let read = read.and_then(|_| {
                if output.len() > limit {
                    return Err(io::Error::other(
                        "single-shot filter output exceeds byte limit",
                    ));
                }
                Ok(())
            });
            if read.is_err() {
                process.stop();
            }
            let wrote = writer
                .join()
                .map_err(|_| io::Error::other("filter input writer panicked"))?;
            read?;
            let status = process.child.wait()?;
            if !status.success() {
                return Err(io::Error::other(format!("filter exited with {status}")));
            }
            // A successful single-shot program can consume only a prefix.
            if let Err(error) = wrote
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            Ok(output)
        })
    }
}

impl FilterLauncher {
    fn filter_command(
        &self,
        repo: &store::Repository,
        script: &[u8],
        path: Option<&[u8]>,
    ) -> io::Result<Command> {
        use std::process::Stdio;

        let (program, mut args) = crate::external_ssh::words(script)?;
        let root = repo.work_dir().unwrap_or_else(|| repo.git_dir());
        let explicit = Path::new(&program);
        let program = if explicit.components().count() != 1
            || matches!(
                explicit.components().next(),
                Some(std::path::Component::CurDir | std::path::Component::ParentDir)
            ) {
            root.join(explicit)
        } else {
            let absolute_path = env::var_os("PATH").unwrap_or_default();
            env::split_paths(&absolute_path)
                .filter(|dir| dir.is_absolute())
                .find_map(|dir| {
                    let mut candidate = dir.join(explicit);
                    if cfg!(windows) && candidate.extension().is_none() {
                        candidate.set_extension("exe");
                    }
                    executable(&candidate).then_some(candidate)
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "filter executable not found on PATH",
                    )
                })?
        };
        let mut child = command(&program, root)?;
        for name in [program.as_path(), Path::new(child.get_program())] {
            let name = name.file_name().unwrap_or_default().as_encoded_bytes();
            let base = if name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(b".exe") {
                &name[..name.len() - 4]
            } else {
                name
            };
            if [
                b"sh".as_slice(),
                b"bash",
                b"dash",
                b"zsh",
                b"ash",
                b"ksh",
                b"fish",
                b"csh",
                b"tcsh",
                b"cmd",
                b"powershell",
                b"pwsh",
                b"busybox",
                b"toybox",
            ]
            .iter()
            .any(|shell| base.eq_ignore_ascii_case(shell))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "shell executable is unsupported for filters",
                ));
            }
        }
        if let Some(path) = path {
            for arg in &mut args {
                if arg
                    .as_encoded_bytes()
                    .windows(2)
                    .any(|pair| matches!(pair, b"%f" | b"%%"))
                {
                    *arg = filter_path_arg(arg.as_encoded_bytes(), path)?;
                }
            }
        }
        child
            .args(args)
            .env("GIT_DIR", repo.git_dir())
            .env("GIT_COMMON_DIR", repo.common_dir())
            .env("GIT_INDEX_FILE", repo.git_dir().join("index"))
            .env("GIT_PREFIX", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(worktree) = repo.work_dir() {
            child.env("GIT_WORK_TREE", worktree);
        } else {
            child.env_remove("GIT_WORK_TREE");
        }
        if !self.overrides.is_empty() {
            let parameters = native_path(&export_parameters(&self.overrides))
                .map_err(|error| io::Error::other(error.to_string()))?;
            child.env("GIT_CONFIG_PARAMETERS", parameters);
        }
        Ok(child)
    }
}

fn filter_path_arg(arg: &[u8], path: &[u8]) -> io::Result<OsString> {
    let valid_path = !path.iter().any(u8::is_ascii_control);
    let mut output = Vec::new();
    let mut rest = arg;
    while let Some(index) = rest
        .windows(2)
        .position(|pair| matches!(pair, b"%f" | b"%%"))
    {
        output.extend_from_slice(&rest[..index]);
        if rest[index + 1] == b'f' {
            if !valid_path {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "control byte in filter %f pathname",
                ));
            }
            output.extend_from_slice(path);
        } else {
            output.push(b'%');
        }
        rest = &rest[index + 2..];
    }
    output.extend_from_slice(rest);
    native_path(&output)
        .map(PathBuf::into_os_string)
        .map_err(|error| io::Error::other(error.to_string()))
}

struct FilterProcess {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::process::ChildStdout>,
}

impl FilterProcess {
    fn new(mut child: std::process::Child) -> io::Result<Self> {
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let mut process = Self {
            child,
            stdin,
            stdout,
        };
        if process.stdin.is_none() || process.stdout.is_none() {
            process.stop();
            return Err(io::Error::other("filter pipes unavailable"));
        }
        Ok(process)
    }

    fn stop(&mut self) {
        self.stdin.take();
        self.stdout.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl io::Write for FilterProcess {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
            .write(input)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
            .flush()
    }
}

impl io::Read for FilterProcess {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.stdout
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
            .read(output)
    }
}

impl rgit_core::filter::Session for FilterProcess {
    fn cancel(&mut self) {
        self.stop();
    }
}

impl Drop for FilterProcess {
    fn drop(&mut self) {
        self.stdin.take();
        self.stdout.take();
        // A cooperating process terminates at EOF. Bound the shutdown wait
        // so a child ignoring EOF does not prevent the Git command exiting.
        let end = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while let Ok(None) = self.child.try_wait() {
            if std::time::Instant::now() >= end {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.stop();
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn filter_path_substitution_preserves_literal_arguments() -> io::Result<()> {
        assert_eq!(
            filter_path_arg(b"--path=%f;also=%f", b"x y' ; $(false)")?,
            OsStr::new("--path=x y' ; $(false);also=x y' ; $(false)")
        );
        assert_eq!(filter_path_arg(b"%%f:%f", b"name")?, OsStr::new("%f:name"));
        for byte in 0..=127 {
            let argument = filter_path_arg(b"%f", &[byte]);
            assert_eq!(argument.is_err(), byte.is_ascii_control(), "{byte}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                filter_path_arg(b"%f", b"native-\xff")?.as_bytes(),
                b"native-\xff"
            );
        }
        Ok(())
    }
}
