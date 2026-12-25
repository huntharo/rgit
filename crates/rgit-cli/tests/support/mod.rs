use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::{TempDir, tempdir};

pub type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

pub fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

pub fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    command
}

fn rgit_command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

/// Preserve the real process boundary for launchers, transports, environment
/// probes and tests of the executable itself. Choose before dispatch, never
/// retry a failed in-process command that could already have written data.
pub fn rgit_subprocess(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root, args).output()?)
}

pub fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = rgit_command(root, args);
    run_rgit_or_spawn(&mut cmd, &[])
}

/// Conservatively decide whether `command` targets the `rgit` binary with a
/// pure local invocation that can run via [`in_process`] without spawning a
/// child process. Never retries after a command has started.
pub fn can_run_in_process(command: &Command) -> bool {
    if command.get_program() != env!("CARGO_BIN_EXE_rgit") {
        return false;
    }
    if std::env::var_os("RGIT_FAILPOINT").is_some() {
        return false;
    }
    for (key, value) in command.get_envs() {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        let Some(val) = value else {
            continue;
        };
        if matches!(
            key_str,
            "RGIT_FAILPOINT"
                | "RGIT_FAILPOINT_READY"
                | "RGIT_FAILPOINT_RELEASE"
                | "GIT_EXTERNAL_DIFF"
                | "GIT_PAGER"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
        ) {
            return false;
        }
        if matches!(
            key_str,
            "GIT_EDITOR" | "GIT_SEQUENCE_EDITOR" | "EDITOR" | "VISUAL"
        ) && !matches!(val.to_str(), Some("" | ":" | "true"))
        {
            return false;
        }
    }
    let args: Vec<Option<&str>> = command.get_args().map(|arg| arg.to_str()).collect();
    let has_any = |needles: &[&str]| {
        args.iter()
            .any(|arg| arg.is_some_and(|s| needles.contains(&s)))
    };
    let mut prev_was_c = false;
    for arg in &args {
        let Some(s) = arg else {
            continue;
        };
        if prev_was_c {
            prev_was_c = false;
            let lower = s.to_ascii_lowercase();
            if lower.starts_with("core.editor=")
                || lower.starts_with("sequence.editor=")
                || lower.starts_with("core.pager=")
                || lower.starts_with("diff.external=")
                || lower.starts_with("filter.")
                || lower.starts_with("gpg.")
                || lower.starts_with("commit.gpgsign=")
                || lower.starts_with("tag.gpgsign=")
                || lower.starts_with("merge.tool=")
                || lower.starts_with("diff.tool=")
                || lower.starts_with("credential.")
                || lower.starts_with("core.sshcommand=")
                || (lower.starts_with("alias.") && lower.contains("=!"))
            {
                return false;
            }
            continue;
        }
        if *s == "-c" {
            prev_was_c = true;
            continue;
        }
        if matches!(
            *s,
            "clone"
                | "fetch"
                | "push"
                | "pull"
                | "ls-remote"
                | "upload-pack"
                | "receive-pack"
                | "upload-archive"
                | "daemon"
                | "http-backend"
                | "credential"
                | "credential-cache"
                | "credential-store"
                | "difftool"
                | "mergetool"
                | "filter-branch"
                | "send-email"
                | "verify-commit"
                | "verify-tag"
                | "submodule"
                | "--paginate"
                | "--filters"
                | "--exec"
                | "-x"
                | "--edit"
                | "-e"
                | "--edit-todo"
                | "--interactive"
                | "-i"
                | "--gpg-sign"
                | "-S"
                | "--show-signature"
                | "--verify-signatures"
                | "--reedit-message"
                | "--continue"
                | "--git-dir"
                | "--work-tree"
        ) || s.starts_with("--git-dir=")
            || s.starts_with("--work-tree=")
            || s.starts_with("--exec=")
            || s.starts_with("--gpg-sign=")
            || (s.starts_with("-S") && s.len() > 2)
            || s.starts_with("-x") && s.len() > 2
        {
            return false;
        }
    }
    if has_any(&["bisect"]) && has_any(&["run"]) {
        return false;
    }
    if has_any(&["remote"]) && has_any(&["update", "prune", "show"]) {
        return false;
    }
    if has_any(&["notes"]) && has_any(&["edit", "append"]) {
        return false;
    }
    if has_any(&["revert"])
        && !has_any(&[
            "--no-edit",
            "-n",
            "--no-commit",
            "--abort",
            "--skip",
            "--quit",
        ])
    {
        return false;
    }
    if let Some(pos) = args.iter().position(|arg| *arg == Some("commit")) {
        let sub_args = &args[pos + 1..];
        let has_non_editor_message = sub_args.iter().any(|arg| {
            arg.is_some_and(|s| {
                matches!(
                    s,
                    "-m" | "--message"
                        | "-F"
                        | "--file"
                        | "-C"
                        | "--reuse-message"
                        | "--no-edit"
                        | "--allow-empty-message"
                        | "--fixup"
                        | "--squash"
                ) || s.starts_with("-m")
                    || s.starts_with("--message=")
                    || s.starts_with("-F")
                    || s.starts_with("--file=")
                    || s.starts_with("-C")
                    || s.starts_with("--reuse-message=")
                    || s.starts_with("--fixup=")
                    || s.starts_with("--squash=")
            })
        });
        if !has_non_editor_message {
            return false;
        }
    }
    if let Some(pos) = args.iter().position(|arg| *arg == Some("tag")) {
        let sub_args = &args[pos + 1..];
        if sub_args.iter().any(|arg| {
            arg.is_some_and(|s| {
                matches!(
                    s,
                    "-s" | "--sign" | "-u" | "--local-user" | "-v" | "--verify"
                ) || s.starts_with("-u")
                    || s.starts_with("--local-user=")
            })
        }) {
            return false;
        }
        let needs_tag_msg = sub_args
            .iter()
            .any(|arg| arg.is_some_and(|s| matches!(s, "-a" | "--annotate")));
        let has_tag_msg = sub_args.iter().any(|arg| {
            arg.is_some_and(|s| {
                matches!(s, "-m" | "--message" | "-F" | "--file")
                    || s.starts_with("-m")
                    || s.starts_with("--message=")
                    || s.starts_with("-F")
                    || s.starts_with("--file=")
            })
        });
        if needs_tag_msg && !has_tag_msg {
            return false;
        }
    }
    if repo_config_may_launch_external(command) {
        return false;
    }
    true
}

fn repo_config_may_launch_external(command: &Command) -> bool {
    let mut dir = command
        .get_current_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let mut iter = command.get_args();
    while let Some(arg) = iter.next() {
        if arg == "-C" {
            if let Some(next) = iter.next() {
                let next_path = Path::new(next);
                dir = if next_path.is_absolute() {
                    next_path.to_path_buf()
                } else {
                    dir.join(next_path)
                };
            }
        } else if !arg.to_str().is_some_and(|s| s.starts_with('-')) {
            break;
        }
    }
    let mut probe = dir.as_path();
    for _ in 0..8 {
        let candidates = [probe.join(".git/config"), probe.join("config")];
        for candidate in candidates {
            if let Ok(bytes) = fs::read(&candidate) {
                let lower = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                if lower.contains("gpgsign")
                    || lower.contains("[gpg")
                    || lower.contains("[filter ")
                    || lower.contains("[credential")
                    || lower.contains("[difftool")
                    || lower.contains("[mergetool")
                    || lower.contains("external =")
                    || lower.contains("sshcommand")
                    || lower.contains("editor =")
                    || lower.contains("pager =")
                {
                    return true;
                }
                return false;
            }
        }
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    false
}

/// Run `command` in process when [`can_run_in_process`] holds, otherwise spawn
/// the configured binary and pipe `stdin` when non-empty.
pub fn run_rgit_or_spawn(command: &mut Command, stdin: &[u8]) -> Result<Output> {
    if can_run_in_process(command) {
        return in_process(command, stdin);
    }
    if stdin.is_empty() {
        return Ok(command.stdin(std::process::Stdio::null()).output()?);
    }
    use std::io::Write;
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut writer = child.stdin.take().ok_or("missing input pipe")?;
    std::thread::scope(|scope| {
        let send = scope.spawn(move || writer.write_all(stdin));
        let output = child.wait_with_output()?;
        let write = send.join().map_err(|_| "stdin writer panicked")?;
        if output.status.success() {
            write?;
        }
        Ok(output)
    })
}

/// Recursively copy a fixture directory (regular files, directories, symlinks)
/// so differential tests can build one repository and clone it for the twin.
pub fn copy_dir_all(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &to)?;
            #[cfg(windows)]
            {
                if from.is_dir() {
                    std::os::windows::fs::symlink_dir(target, &to)?;
                } else {
                    std::os::windows::fs::symlink_file(target, &to)?;
                }
            }
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Adapt existing fixture builders with explicit env/env_remove entries.
/// Command does not expose env_clear or custom stdio, so those builders must
/// continue to spawn the binary.
pub fn in_process(command: &Command, stdin: &[u8]) -> Result<Output> {
    assert_eq!(command.get_program(), env!("CARGO_BIN_EXE_rgit"));
    let result = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: command
            .get_current_dir()
            .unwrap_or(Path::new("."))
            .to_owned(),
        args: command.get_args().map(ToOwned::to_owned).collect(),
        env: command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
            .collect(),
        stdin: stdin.to_vec(),
    });
    #[cfg(unix)]
    let status =
        std::os::unix::process::ExitStatusExt::from_raw(i32::from(result.status_code) << 8);
    #[cfg(windows)]
    let status = std::os::windows::process::ExitStatusExt::from_raw(u32::from(result.status_code));
    Ok(Output {
        status,
        stdout: result.stdout,
        stderr: result.stderr,
    })
}

pub fn fixture(hash: &str) -> Result<TempDir> {
    let root = tempdir()?;
    git(
        root.path(),
        &["init", "-b", "main", "--object-format", hash],
    )?;
    fs::write(root.path().join("file.txt"), b"first\n\0binary\xff\n")?;
    git(root.path(), &["add", "file.txt"])?;
    git(root.path(), &["commit", "-m", "first"])?;
    git(root.path(), &["branch", "other"])?;
    git(root.path(), &["tag", "-a", "v1", "-m", "annotated"])?;
    Ok(root)
}

pub fn same(root: &Path, args: &[&str]) -> Result {
    compare(root, args, rgit)
}

pub fn same_subprocess(root: &Path, args: &[&str]) -> Result {
    compare(root, args, rgit_subprocess)
}

fn compare(root: &Path, args: &[&str], runner: fn(&Path, &[&str]) -> Result<Output>) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = runner(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    if expected.status.success() {
        assert!(
            actual.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
    }
    Ok(())
}

/// Writes an executable script that another process will run.
///
/// All tests share one multi-threaded process. A writable descriptor opened
/// here is inherited by every child that a sibling test forks until that child
/// calls `exec`, and Linux refuses to execute a file with a writer open
/// (`ETXTBSY`). A short-lived `/bin/sh` therefore writes the file, so this
/// process never holds a writable descriptor for an executable.
pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) -> Result {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;

        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\"", "write_executable"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or("missing script input stream")?;
        stdin.write_all(contents.as_ref())?;
        drop(stdin);
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("writing {}: {status}", path.display()).into());
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    fs::write(path, contents)?;
    Ok(())
}

/// Rebuild a disposable index from its stage listing without a TREE hint.
/// Keep the full header-verification oracle independent of cached commits.
pub fn uncached_index(root: &Path) -> Result {
    use std::io::{Seek, Write};
    use std::process::Stdio;
    let rows = git(root, &["ls-files", "-s", "-z"])?.stdout;
    let mut input = tempfile::tempfile()?;
    input.write_all(&rows)?;
    input.rewind()?;
    fs::remove_file(root.join(".git/index"))?;
    assert!(
        git_command(root)
            .args(["update-index", "-z", "--index-info"])
            .stdin(Stdio::from(input))
            .status()?
            .success()
    );
    assert_eq!(git(root, &["ls-files", "-s", "-z"])?.stdout, rows);
    Ok(())
}
