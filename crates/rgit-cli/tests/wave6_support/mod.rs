use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use crate::support::{Result, git, git_command};

#[derive(Clone, Copy, Debug)]
pub enum Driver {
    Git,
    Rgit,
}

pub fn command(driver: Driver, root: &Path) -> Command {
    match driver {
        Driver::Git => git_command(root),
        Driver::Rgit => {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.arg("-C")
                .arg(root)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
            cmd
        }
    }
}

pub fn pipe(command: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    std::thread::scope(|scope| {
        // Some commands stream output while reading stdin.
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        match writer.join().map_err(|_| "stdin writer panicked")? {
            Err(error)
                if error.kind() == std::io::ErrorKind::BrokenPipe && !output.status.success() => {}
            result => result?,
        }
        Ok(output)
    })
}

pub fn run(driver: Driver, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut cmd = command(driver, root);
    cmd.args(args);
    if input.is_empty() {
        return Ok(cmd.output()?);
    }
    pipe(&mut cmd, input)
}

pub fn success(driver: Driver, root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let output = run(driver, root, args, input)?;
    assert!(
        output.status.success(),
        "{driver:?} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

pub fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if backend == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = git_command(root).args(&args).output()?;
    if backend == "reftable" && String::from_utf8_lossy(&output.stderr).contains("unknown option") {
        eprintln!("SKIP {hash}/{backend}: C Git lacks reftable support");
        return Ok(false);
    }
    assert!(output.status.success(), "{hash}/{backend}: {output:?}");
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "gc.auto", "0"])?;
    fs::write(root.join("tracked"), b"base\n")?;
    git(root, &["add", "tracked"])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(true)
}
