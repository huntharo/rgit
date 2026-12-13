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
    signing::gpg,
    store::{
        self,
        config_stack::{self, Setting},
    },
};

use crate::{Result, native_path, worktree_prefix};

pub(crate) fn setting<'a>(
    settings: &'a [Setting],
    section: &[u8],
    subsection: Option<&[u8]>,
    name: &[u8],
) -> Option<&'a Setting> {
    settings.iter().rev().find(|setting| {
        let entry = &setting.entry;
        entry.section.as_ref() == section
            && entry.subsection.as_deref() == subsection
            && entry.name.as_slice() == name
    })
}

pub(crate) struct GpgLauncher<'a> {
    pub(crate) repo: &'a Repository,
    pub(crate) settings: &'a [Setting],
}

impl GpgLauncher<'_> {
    pub(crate) fn program(&self, format: gpg::Format) -> Result<Command> {
        let select = |subsection, name| setting(self.settings, b"gpg", subsection, name);
        let (default, configured) = match format {
            gpg::Format::OpenPgp => (
                "gpg",
                self.settings.iter().rev().find(|setting| {
                    let entry = &setting.entry;
                    entry.section.as_ref() == b"gpg"
                        && matches!(entry.subsection.as_deref(), None | Some(b"openpgp"))
                        && entry.name.as_slice() == b"program"
                }),
            ),
            gpg::Format::X509 => ("gpgsm", select(Some(b"x509"), b"program")),
        };
        let path = if let Some(configured) = configured {
            if !configured.protected() {
                require_trust(self.repo, self.settings)?;
            }
            native_path(configured.entry.value.as_deref().unwrap_or_default())?.into_os_string()
        } else {
            OsString::from(default)
        };
        let root = self.repo.work_dir().unwrap_or_else(|| self.repo.git_dir());
        Ok(literal_command(&path, root)?)
    }
}

impl gpg::Runner for GpgLauncher<'_> {
    fn run(
        &self,
        format: gpg::Format,
        operation: gpg::Operation<'_>,
        payload: &[u8],
    ) -> io::Result<gpg::Output> {
        use std::{
            io::{Seek, Write},
            process::Stdio,
        };

        let mut child = self
            .program(format)
            .map_err(|error| io::Error::other(error.to_string()))?;
        child.args(["--status-fd=2", "--batch", "--no-tty"]);
        let mut input = tempfile::tempfile()?;
        input.write_all(payload)?;
        input.rewind()?;

        let mut signature_file = None;
        match operation {
            gpg::Operation::Sign { key } => {
                if let Some(key) = key {
                    if key.is_empty() || key.iter().any(u8::is_ascii_control) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid signing key id",
                        ));
                    }
                    let mut arg = OsString::from("--local-user=");
                    arg.push(
                        native_path(key)
                            .map_err(|error| io::Error::other(error.to_string()))?
                            .as_os_str(),
                    );
                    child.arg(arg);
                }
                child.args(["--armor", "--detach-sign"]);
            }
            gpg::Operation::Verify { armor } => {
                let mut file = tempfile::Builder::new()
                    .prefix("rgit-signature-")
                    .tempfile()?;
                file.write_all(armor)?;
                child.arg("--verify").arg(file.path()).arg("-");
                signature_file = Some(file);
            }
        }
        let mut child = child
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let result = std::thread::scope(|scope| {
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("GnuPG stdout unavailable"))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("GnuPG stderr unavailable"))?;
            let stderr =
                std::thread::Builder::new().spawn_scoped(scope, move || read_gpg_output(stderr))?;
            let stdout = read_gpg_output(stdout);
            if stdout.is_err() {
                let _ = child.kill();
            }
            let stderr = stderr
                .join()
                .map_err(|_| io::Error::other("GnuPG status reader panicked"))??;
            Ok(gpg::Output {
                success: child.wait()?.success(),
                stdout: stdout?,
                stderr,
            })
        });
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(signature_file);
        result
    }
}

fn read_gpg_output(stream: impl io::Read) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let mut output = Vec::new();
    stream
        .take(gpg::OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut output)?;
    if output.len() > gpg::OUTPUT_LIMIT {
        return Err(io::Error::other("GnuPG output exceeds byte limit"));
    }
    Ok(output)
}

pub(crate) fn edit(
    repo: &Repository,
    settings: &[Setting],
    initial: &[u8],
    sequence: bool,
) -> Result<Vec<u8>> {
    use std::io::{IsTerminal, Read, Write};

    let configured = |section, name| -> Result<Option<OsString>> {
        let Some(setting) = setting(settings, section, None, name) else {
            return Ok(None);
        };
        if !setting.protected() {
            require_trust(repo, settings)?;
        }
        let value = native_path(setting.entry.value.as_deref().unwrap_or_default())?;
        Ok(Some(value.into_os_string()))
    };
    let normal = || -> Result<OsString> {
        if let Some(editor) = rgit_core::environment::var_os("GIT_EDITOR") {
            return Ok(editor);
        }
        if let Some(editor) = configured(b"core", b"editor")? {
            return Ok(editor);
        }
        let terminal = rgit_core::environment::var_os("TERM").is_some_and(|term| term != "dumb");
        if terminal && let Some(editor) = rgit_core::environment::var_os("VISUAL") {
            return Ok(editor);
        }
        rgit_core::environment::var_os("EDITOR")
            .or_else(|| {
                (terminal && !crate::runner::captured() && io::stdin().is_terminal())
                    .then(|| OsString::from("vi"))
            })
            .ok_or_else(|| "set GIT_EDITOR or core.editor to edit this message".into())
    };
    let editor = if sequence {
        match rgit_core::environment::var_os("GIT_SEQUENCE_EDITOR") {
            Some(editor) => editor,
            None => match configured(b"sequence", b"editor")? {
                Some(editor) => editor,
                None => normal()?,
            },
        }
    } else {
        normal()?
    };
    if editor == ":" {
        return Ok(initial.to_vec());
    }
    crate::runner::require_process()?;
    let (program, args) = crate::external_ssh::words(crate::os_bytes(&editor)?.as_ref())?;
    let root = repo.work_dir().unwrap_or_else(|| repo.git_dir());
    let dir = tempfile::Builder::new().prefix("rgit-editor-").tempdir()?;
    let name = if sequence {
        "git-rebase-todo"
    } else {
        "message"
    };
    let path = dir.path().join(name);
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?
        .write_all(initial)?;
    let status = literal_command(&program, root)?
        .args(args)
        .arg(&path)
        .status()?;
    if !status.success() {
        return Err(format!("editor exited with {status}").into());
    }
    let limit = 8 * 1024 * 1024;
    let mut result = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut result)?;
    if result.len() as u64 > limit {
        return Err("editor output exceeds size limit".into());
    }
    Ok(result)
}

pub(crate) fn pager(
    directory: &Path,
    name: &str,
    default: bool,
    force: bool,
    overrides: &[OsString],
) -> Result<Option<std::process::Child>> {
    use std::process::Stdio;

    if !crate::terminal::is_terminal() {
        return Ok(None);
    }
    let repo = discover(directory)?;
    let settings = settings(directory, repo.as_ref(), overrides)?;
    let specific = setting(&settings, b"pager", None, name.as_bytes());
    let (enabled, specific) = match specific {
        Some(setting) => match setting.entry.boolean() {
            Ok(enabled) => (enabled, None),
            Err(_) => (true, Some(setting)),
        },
        None => (default, None),
    };
    if !enabled && !force {
        return Ok(None);
    }
    let command = if let Some(command) = rgit_core::environment::var_os("GIT_PAGER") {
        command
    } else if let Some(config) = specific.or_else(|| setting(&settings, b"core", None, b"pager")) {
        if !config.protected()
            && let Some(repo) = &repo
        {
            require_trust(repo, &settings)?;
        }
        native_path(config.entry.value.as_deref().unwrap_or_default())?.into_os_string()
    } else {
        rgit_core::environment::var_os("PAGER").unwrap_or_else(|| OsString::from("less"))
    };
    if command.is_empty() || command == "cat" {
        return Ok(None);
    }
    let (program, args) = crate::external_ssh::words(crate::os_bytes(&command)?.as_ref())?;
    let mut pager = literal_command(&program, directory)?;
    if rgit_core::environment::var_os("LESS").is_none() {
        pager.env("LESS", "FRX");
    }
    Ok(Some(pager.args(args).stdin(Stdio::piped()).spawn()?))
}

pub(crate) struct RebaseLauncher<'a> {
    pub(crate) repo: &'a Repository,
    pub(crate) settings: &'a [Setting],
    pub(crate) overrides: &'a [OsString],
}

impl RebaseLauncher<'_> {
    fn exec_command(&self, script: &[u8]) -> Result<Command> {
        require_trust(self.repo, self.settings)?;
        let root = self
            .repo
            .work_dir()
            .ok_or("rebase exec requires a worktree")?;
        let (program, args) = crate::external_ssh::words(script)?;
        let mut child = literal_command(&program, root)?;
        repository_env(
            &mut child,
            root,
            Some(self.repo),
            self.overrides,
            ChildKind::Command,
        )?;
        child.args(args);
        Ok(child)
    }
}

impl rgit_core::write::RebaseRunner for RebaseLauncher<'_> {
    fn edit_todo(&self, initial: &[u8]) -> io::Result<Vec<u8>> {
        edit(self.repo, self.settings, initial, true)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn edit_message(&self, initial: &[u8]) -> io::Result<Vec<u8>> {
        edit(self.repo, self.settings, initial, false)
            .map(|text| crate::edited_message(&text))
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn validate_exec(&self, script: &[u8]) -> io::Result<()> {
        self.exec_command(script)
            .map(drop)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn exec(&self, script: &[u8]) -> io::Result<()> {
        let status = self
            .exec_command(script)
            .map_err(|error| io::Error::other(error.to_string()))?
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "rebase exec exited with {status}"
            )));
        }
        Ok(())
    }
}

pub(crate) struct BisectLauncher<'a, W> {
    child: Command,
    args: &'a [OsString],
    out: &'a mut W,
}

impl<'a, W: io::Write> BisectLauncher<'a, W> {
    pub(crate) fn new(
        repo: &Repository,
        settings: &[Setting],
        overrides: &[OsString],
        args: &'a [OsString],
        out: &'a mut W,
    ) -> Result<Self> {
        require_trust(repo, settings)?;
        let root = repo.work_dir().ok_or("bisect run requires a worktree")?;
        let (program, tail) = args
            .split_first()
            .ok_or("bisect run requires a test command")?;
        let mut child = literal_command(program, root)?;
        repository_env(&mut child, root, Some(repo), overrides, ChildKind::Command)?;
        child.args(tail);
        Ok(Self { child, args, out })
    }
}

impl<W: io::Write> rgit_core::write::BisectRunner for BisectLauncher<'_, W> {
    fn test(&mut self, _candidate: rgit_core::ObjectId) -> io::Result<i32> {
        write!(self.out, "running")?;
        for arg in self.args {
            write!(self.out, " {arg:?}")?;
        }
        writeln!(self.out)?;
        self.out.flush()?;
        Ok(self.child.status()?.code().unwrap_or(-1))
    }
}

pub fn discover(directory: &Path) -> Result<Option<Repository>> {
    match Repository::discover_history(directory) {
        Ok(repo) => Ok(Some(repo)),
        Err(rgit_core::Error::Store(error)) if matches!(*error, store::Error::NotRepository(_)) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Check repository ownership using protected settings.
/// Refuse a bare repository found by walking from `directory` when protected
/// configuration (system, global or command line; never the repository's
/// own) sets `safe.bareRepository=explicit`, as C Git does. A
/// Git directory named `.git`, or one below `.git/worktrees/` or
/// `.git/modules/`, belongs to a worktree or submodule and stays admitted.
pub fn admit_repository(directory: &Path, overrides: &[OsString]) -> Result<()> {
    let settings = config_stack::load(directory, None, None, true, overrides)?;
    admit_with_settings(directory, &settings)
}

pub(super) fn admit_with_settings(directory: &Path, settings: &[Setting]) -> Result<()> {
    let mut safe = config_stack::safe_directories(settings)?;
    for entry in &mut safe {
        // Only the literal dot is relative to the invocation directory.
        if entry.as_os_str() == "." {
            *entry = directory.to_owned();
        }
    }
    store::Repository::check_ownership(directory, &safe)?;
    let mut explicit = false;
    for setting in settings {
        if setting.protected() && config_stack::matches_key(&setting.entry, b"safe.bareRepository")?
        {
            explicit = setting
                .entry
                .value
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(b"explicit"));
        }
    }
    if !explicit || store::discover::Selection::explicit_git_dir().is_some() {
        return Ok(());
    }
    let repo = match Repository::discover(directory) {
        Ok(repo) => repo,
        Err(_) => return Ok(()),
    };
    if repo.work_dir().is_some() || inside_dot_git(repo.git_dir()) {
        return Ok(());
    }
    Err(format!(
        "cannot use bare repository '{}' (safe.bareRepository is 'explicit')",
        repo.git_dir().display()
    )
    .into())
}

fn inside_dot_git(git_dir: &Path) -> bool {
    if git_dir.file_name() == Some(std::ffi::OsStr::new(".git")) {
        return true;
    }
    let parts: Vec<_> = git_dir.components().map(|part| part.as_os_str()).collect();
    parts
        .windows(2)
        .any(|pair| pair[0] == ".git" && (pair[1] == "worktrees" || pair[1] == "modules"))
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
) -> Result<Option<u8>> {
    if !valid_name(name.as_encoded_bytes()) {
        return Err("invalid external Git command name".into());
    }
    for prefix in ["rgit-", "git-"] {
        let mut candidate = OsString::from(prefix);
        candidate.push(name);
        if let Some(program) = find(directory, &candidate) {
            let mut child = command(&program, directory)?;
            repository_env(&mut child, directory, repo, overrides, ChildKind::Plugin)?;
            return Ok(Some(exit_code(child.args(args).status()?)));
        }
    }
    Ok(None)
}

pub fn shell_alias(
    directory: &Path,
    repo: Option<&Repository>,
    script: &[u8],
    args: &[OsString],
    overrides: &[OsString],
) -> Result<u8> {
    let mut child = shell(directory, script, args)?;
    repository_env(
        &mut child,
        directory,
        repo,
        overrides,
        ChildKind::ShellAlias,
    )?;
    Ok(exit_code(child.status()?))
}

/// Repository-location variables a nested Git command must not inherit
/// from the superproject.
const LOCAL_REPO_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Run an operator-supplied `submodule foreach` command inside one module.
/// A single argument is a shell command; several arguments are a literal
/// argument vector. The module's Git directory is exposed as `.git`.
pub fn submodule_command(
    worktree: &Path,
    argv: &[OsString],
    vars: &[(&str, OsString)],
    overrides: &[OsString],
) -> Result<u8> {
    let mut child = match argv {
        [] => return Err("submodule foreach requires a command".into()),
        [script] => shell(worktree, script.as_encoded_bytes(), &[])?,
        [program, args @ ..] => {
            let path = Path::new(program);
            let resolved = if path.components().count() > 1 {
                worktree.join(path)
            } else {
                find(worktree, program)
                    .ok_or_else(|| format!("unknown command '{}'", program.to_string_lossy()))?
            };
            let mut child = command(&resolved, worktree)?;
            child.args(args);
            child
        }
    };
    for name in LOCAL_REPO_ENV {
        child.env_remove(name);
    }
    child.env("GIT_DIR", ".git");
    let search = search_path(worktree);
    if !search.is_empty() {
        child.env("PATH", env::join_paths(&search)?);
    }
    if rgit_core::environment::var_os("GIT_EXEC_PATH").is_none()
        && let Some(dir) = env::current_exe()?.parent()
    {
        child.env("GIT_EXEC_PATH", dir);
    }
    if !overrides.is_empty() {
        child.env(
            "GIT_CONFIG_PARAMETERS",
            native_path(&export_parameters(overrides))?,
        );
    }
    for (name, value) in vars {
        child.env(name, value);
    }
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
    crate::runner::require_process()?;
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
    rgit_core::environment::var_os("GIT_EXEC_PATH")
        .into_iter()
        .map(PathBuf::from)
        .chain(
            rgit_core::environment::var_os("PATH")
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

enum ChildKind {
    Plugin,
    Command,
    ShellAlias,
}

fn repository_env(
    child: &mut Command,
    directory: &Path,
    repo: Option<&Repository>,
    overrides: &[OsString],
    kind: ChildKind,
) -> Result<()> {
    // Git for Windows passes the inherited environment through to external
    // subcommands. Only apply core.unsetenvvars for repository-run children.
    #[cfg(windows)]
    if !matches!(kind, ChildKind::Plugin) {
        let settings = settings(directory, repo, overrides)?;
        let names = setting(&settings, b"core", None, b"unsetenvvars")
            .and_then(|s| s.entry.value.as_deref())
            .unwrap_or(b"PERL5LIB");
        for name in std::str::from_utf8(names)?.split(',').map(str::trim) {
            if !name.is_empty() && !name.contains(['=', '\0']) {
                child.env_remove(name);
            }
        }
    }
    let search = search_path(directory);
    if !search.is_empty() {
        child.env("PATH", env::join_paths(&search)?);
    }
    if let Some(exec) = rgit_core::environment::var_os("GIT_EXEC_PATH") {
        child.env("GIT_EXEC_PATH", directory.join(exec));
    } else if let Some(dir) = env::current_exe()?.parent() {
        child.env("GIT_EXEC_PATH", dir);
    }
    if let Some(repo) = repo {
        if matches!(kind, ChildKind::ShellAlias) {
            child.current_dir(repo.work_dir().unwrap_or_else(|| repo.git_dir()));
        }
        child.env("GIT_DIR", repo.git_dir());
        let index = rgit_core::environment::var_os("GIT_INDEX_FILE").map_or_else(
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
    let mut parameters = rgit_core::environment::var_os("GIT_CONFIG_PARAMETERS")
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
        if let Some(response) =
            crate::credential_cli::built_in(directory, first, args.as_slice(), operation, input)?
        {
            return Ok(Some(response));
        }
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
            use rgit_core::write::Hook;
            let path = base.join(hook.name());
            if matches!(hook, Hook::PostMerge | Hook::PostIndexChange) {
                // Git for Windows also recognizes extensionless hook scripts.
                if executable(&path)
                    || (cfg!(windows)
                        && (path.is_file() || executable(&path.with_extension("exe"))))
                {
                    return Err(format!("unsupported {} hook", hook.name()).into());
                }
                continue;
            }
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
        } else if let Some(index) = rgit_core::environment::var_os("GIT_INDEX_FILE") {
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
        let mut child = literal_command(&program, root)?;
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

fn literal_command(program: &OsStr, root: &Path) -> io::Result<Command> {
    if program.is_empty()
        || program.as_encoded_bytes().starts_with(b"-")
        || program.as_encoded_bytes().iter().any(u8::is_ascii_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid executable path",
        ));
    }
    let explicit = Path::new(program);
    let program = if explicit.components().count() != 1
        || matches!(
            explicit.components().next(),
            Some(std::path::Component::CurDir | std::path::Component::ParentDir)
        ) {
        root.join(explicit)
    } else {
        let absolute_path = rgit_core::environment::var_os("PATH").unwrap_or_default();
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
                io::Error::new(io::ErrorKind::NotFound, "executable not found on PATH")
            })?
    };
    let child = command(&program, root)?;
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
                "shell executable is unsupported for literal commands",
            ));
        }
    }
    Ok(child)
}

pub(crate) struct FsmonitorHook;

impl rgit_core::fsmonitor::HookRunner for FsmonitorHook {
    fn query(
        &self,
        repo: &Repository,
        path: &[u8],
        version: u8,
        token: &[u8],
    ) -> io::Result<Vec<u8>> {
        use std::{
            io::{Read, Seek},
            process::Stdio,
            time::{Duration, Instant},
        };

        let root = repo
            .work_dir()
            .ok_or_else(|| io::Error::other("fsmonitor requires a worktree"))?;
        let path = native_path(path).map_err(|error| io::Error::other(error.to_string()))?;
        let token = native_path(token).map_err(|error| io::Error::other(error.to_string()))?;
        let mut output = tempfile::tempfile()?;
        let mut child = literal_command(path.as_os_str(), root)?
            .args([OsString::from(version.to_string()), token.into_os_string()])
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_millis(350);
        let limit = rgit_core::fsmonitor::MAX_RESPONSE as u64;
        let result = (|| {
            loop {
                if output.metadata()?.len() > limit {
                    return Err(io::Error::other(
                        "fsmonitor hook response exceeds byte limit",
                    ));
                }
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        return Err(io::Error::other("fsmonitor hook failed"));
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            output.rewind()?;
            let mut bytes = Vec::new();
            output.take(limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > limit {
                return Err(io::Error::other(
                    "fsmonitor hook response exceeds byte limit",
                ));
            }
            Ok(bytes)
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
}

pub struct ReceiveLauncher(Hooks);

impl ReceiveLauncher {
    pub fn new(repo: &Repository, overrides: &[OsString]) -> Result<Self> {
        use rgit_core::write::Hook;
        let directory = repo.work_dir().unwrap_or_else(|| repo.git_dir());
        let launcher = Hooks::new(
            repo,
            directory,
            overrides,
            &[
                Hook::PreReceive,
                Hook::Update,
                Hook::PostReceive,
                Hook::ProcReceive,
                Hook::PostUpdate,
                Hook::PushToCheckout,
                Hook::ReferenceTransaction,
            ],
        )?;
        for hook in [
            Hook::ProcReceive,
            Hook::PostUpdate,
            Hook::PushToCheckout,
            Hook::ReferenceTransaction,
        ] {
            if launcher.paths.contains_key(hook.name()) {
                return Err("unsupported receive-side hook".into());
            }
        }
        Ok(Self(launcher))
    }
}

fn receive_hook(hook: rgit_core::transport::server::ReceiveHook) -> rgit_core::write::Hook {
    use rgit_core::{transport::server::ReceiveHook, write::Hook};
    match hook {
        ReceiveHook::PreReceive => Hook::PreReceive,
        ReceiveHook::Update => Hook::Update,
        ReceiveHook::PostReceive => Hook::PostReceive,
    }
}

impl rgit_core::transport::server::ReceiveHooks for ReceiveLauncher {
    fn enabled(&self, hook: rgit_core::transport::server::ReceiveHook) -> bool {
        self.0.paths.contains_key(receive_hook(hook).name())
    }

    fn run(
        &self,
        hook: rgit_core::transport::server::ReceiveHook,
        call: rgit_core::transport::server::ReceiveHookCall<'_>,
    ) -> io::Result<bool> {
        let run = || -> Result<bool> {
            use std::{io::Write, process::Stdio};
            let hooks = &self.0;
            let Some(path) = hooks.paths.get(receive_hook(hook).name()) else {
                return Ok(true);
            };
            let mut child = command(path, &hooks.gitdir)?;
            child
                .env("GIT_DIR", &hooks.gitdir)
                .stdout(Stdio::inherit())
                .stdin(Stdio::piped());
            // Hook stdout and stderr belong on the diagnostic stream, never
            // on the packet stream.
            child.stdout(std::io::stderr());
            for (name, _) in env::vars_os() {
                if name.as_encoded_bytes().starts_with(b"GIT_PUSH_OPTION_") {
                    child.env_remove(name);
                }
            }
            if let Some(options) = call.push_options {
                child.env("GIT_PUSH_OPTION_COUNT", options.len().to_string());
                for (index, option) in options.iter().enumerate() {
                    child.env(format!("GIT_PUSH_OPTION_{index}"), native_path(option)?);
                }
            }
            if let Some(quarantine) = call.quarantine {
                child
                    .env("GIT_QUARANTINE_PATH", quarantine)
                    .env("GIT_OBJECT_DIRECTORY", quarantine)
                    .env(
                        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                        hooks.gitdir.join("objects"),
                    );
            }
            for arg in call.args {
                child.arg(native_path(arg)?);
            }
            let mut process = child.spawn()?;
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
            Ok(status.success())
        };
        run().map_err(|error| io::Error::other(error.to_string()))
    }
}

#[cfg(unix)]
pub fn start_credential_cache(directory: &Path, socket: &Path) -> io::Result<()> {
    use std::{io::Read, os::unix::process::CommandExt, process::Stdio};

    let mut daemon = command(&env::current_exe()?, directory)?;
    daemon
        .args(["credential-cache", "--socket"])
        .arg(socket)
        .arg("daemon")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut daemon = daemon.spawn()?;
    let mut ready = [0; 3];
    let result = daemon
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("credential-cache readiness pipe unavailable"))
        .and_then(|mut pipe| pipe.read_exact(&mut ready));
    if result.is_err() || ready != *b"ok\n" {
        let _ = daemon.kill();
        daemon.wait()?;
        return Err(io::Error::other("credential-cache daemon failed to start"));
    }
    let _ = std::thread::Builder::new()
        .name("rgit-credential-cache".into())
        .spawn(move || {
            let _ = daemon.wait();
        });
    Ok(())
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
