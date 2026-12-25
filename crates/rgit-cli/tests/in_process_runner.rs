//! Compare the same parser and handlers across a real process boundary.
use crate::support::{Result, fixture, git, in_process, rgit, rgit_subprocess};
use std::{fs, path::Path, process::Command, sync::Barrier};

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", root.join("absent"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    cmd
}

#[test]
fn binary_parity_includes_parser_errors_and_binary_output() -> Result {
    for hash in ["sha1", "sha256"] {
        let root = fixture(hash)?;
        for args in [
            &["--version"][..],
            &["status", "--help"],
            &["ls-files", "--invalid-option"],
            &["status", "--invalid-option"],
            &["-C", "missing", "status"],
            &["cat-file", "blob", "HEAD:file.txt"],
            &["rev-parse", "--verify", "missing"],
            &["status", "--porcelain=v2", "-z"],
            &["diff", "--exit-code"],
            &["-c", "alias.files=ls-files -z", "files"],
        ] {
            let expected = rgit_subprocess(root.path(), args)?;
            assert_eq!(rgit(root.path(), args)?, expected, "{hash} {args:?}");
        }
    }
    Ok(())
}

#[test]
fn piped_stdin_and_diagnostics_match_the_binary() -> Result {
    use crate::checkout_index_refs_geometric::stream_subprocess;
    let root = fixture("sha1")?;
    for (args, input) in [
        (&["hash-object", "--stdin"][..], &b"ab\0c\xff\n"[..]),
        (&["cat-file", "--batch"], b"HEAD:file.txt\nmissing\n"),
        (&["apply", "--check", "-"], b"bad patch\n"),
    ] {
        let cmd = command(root.path(), args);
        let actual = in_process(&cmd, input)?;
        assert_eq!(actual, stream_subprocess(cmd, &[], input)?, "{args:?}");
    }
    Ok(())
}

#[test]
fn concurrent_requests_isolate_directories_config_and_streams() -> Result {
    let cwd = std::env::current_dir()?;
    let global = std::env::var_os("GIT_CONFIG_GLOBAL");
    let barrier = Barrier::new(4);
    let roots = [
        fixture("sha1")?,
        fixture("sha256")?,
        fixture("sha1")?,
        fixture("sha256")?,
    ];
    for (i, root) in roots.iter().enumerate() {
        fs::create_dir(root.path().join("nested"))?;
        fs::write(root.path().join("global"), format!("[test]\nroot = {i}\n"))?;
    }
    std::thread::scope(|scope| -> Result {
        let mut workers = Vec::new();
        for (i, root) in roots.iter().enumerate() {
            let barrier = &barrier;
            workers.push(scope.spawn(move || -> std::result::Result<(), String> {
                barrier.wait();
                for j in 0..4 {
                    let args = ["-C", "nested", "-C", "..", "config", "--get", "test.root"];
                    let mut cmd = command(root.path(), &args);
                    cmd.env("GIT_CONFIG_GLOBAL", root.path().join("global"));
                    let output = in_process(&cmd, &[]).map_err(|e| e.to_string())?;
                    assert_eq!(output.stdout, format!("{i}\n").as_bytes(), "{output:?}");
                    assert!(output.status.success() && output.stderr.is_empty());
                    let variable = format!("MISSING_PWR710_{i}_{j}");
                    let arg = format!("--config-env=test.key={variable}");
                    let mut missing = command(root.path(), &[&arg, "config", "test.key"]);
                    missing.env_remove(&variable);
                    let failure = in_process(&missing, &[]).map_err(|e| e.to_string())?;
                    assert!(!failure.status.success() && failure.stdout.is_empty());
                    assert!(String::from_utf8_lossy(&failure.stderr).contains(&variable));
                    let input = format!("{i}-{j}\n");
                    let cmd = command(root.path(), &["stripspace"]);
                    assert_eq!(
                        in_process(&cmd, input.as_bytes())
                            .map_err(|e| e.to_string())?
                            .stdout,
                        input.as_bytes()
                    );
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().map_err(|_| "runner panicked")??;
        }
        Ok(())
    })?;
    assert_eq!(std::env::current_dir()?, cwd);
    assert_eq!(std::env::var_os("GIT_CONFIG_GLOBAL"), global);
    Ok(())
}

#[test]
fn environment_removal_and_pathspec_flags_do_not_leak() -> Result {
    let root = fixture("sha1")?;
    let mut cmd = command(
        root.path(),
        &["--config-env=test.key=PATH", "config", "test.key"],
    );
    cmd.env_remove("PATH");
    let missing = in_process(&cmd, &[])?;
    assert!(!missing.status.success());
    assert_eq!(missing, cmd.output()?);
    cmd.env("PATH", "for-this-request");
    assert_eq!(in_process(&cmd, &[])?.stdout, b"for-this-request\n");
    let literal = rgit(root.path(), &["--literal-pathspecs", "ls-files", "*.txt"])?;
    assert!(literal.status.success() && literal.stdout.is_empty());
    assert_eq!(
        rgit(root.path(), &["ls-files", "*.txt"])?.stdout,
        b"file.txt\n"
    );
    Ok(())
}

#[test]
fn status_and_diff_use_current_quote_and_color_settings() -> Result {
    let root = fixture("sha1")?;
    let p = root.path();
    fs::write(p.join("café"), b"first\n")?;
    git(p, &["add", "café"])?;
    fs::write(p.join("café"), b"second\n")?;
    for args in [&["status", "--short"][..], &["diff", "--name-only"]] {
        for (quote, color) in [("false", "always"), ("true", "never")] {
            let options = [
                "-c",
                &format!("core.quotePath={quote}"),
                "-c",
                &format!("color.ui={color}"),
            ];
            let args = [options.as_slice(), args].concat();
            let output = rgit(p, &args)?;
            assert_eq!(output, rgit_subprocess(p, &args)?);
            assert!(output.status.success(), "{output:?}");
            if args.contains(&"status") {
                assert_eq!(output.stdout.contains(&0x1b), color == "always");
            }
            assert_eq!(!output.stdout.is_ascii(), quote == "false");
        }
    }
    Ok(())
}

#[test]
fn shell_alias_cannot_launch_from_a_captured_request() -> Result {
    let root = fixture("sha1")?;
    let cmd = command(
        root.path(),
        &["-c", "alias.probe=!echo ran > marker", "probe"],
    );
    let result = in_process(&cmd, &[])?;
    assert!(!result.status.success(), "{result:?}");
    assert!(!root.path().join("marker").exists());
    Ok(())
}

#[test]
fn can_run_in_process_rejects_signing_editors_and_repo_launchers() -> Result {
    use crate::support::can_run_in_process;

    let root = fixture("sha1")?;
    // Plain local commands are eligible.
    assert!(can_run_in_process(&command(root.path(), &["status"])));
    assert!(can_run_in_process(&command(
        root.path(),
        &["tag", "-a", "-m", "unsigned", "v2"]
    )));
    // Signed/verified tags and rebase --edit-todo always require a subprocess.
    for args in [
        &["tag", "-s", "-m", "signed", "v-s"][..],
        &["tag", "-u", "test-id", "-m", "signed", "v-u"],
        &["tag", "-v", "v1"],
        &["rebase", "--edit-todo"],
        &["-C", ".", "commit", "-q"],
    ] {
        assert!(
            !can_run_in_process(&command(root.path(), args)),
            "expected subprocess for {args:?}"
        );
    }
    // Custom editor scripts require a subprocess.
    let mut seq = command(root.path(), &["rebase", "main"]);
    seq.env("GIT_SEQUENCE_EDITOR", "/tmp/custom-editor.sh");
    assert!(!can_run_in_process(&seq));
    // Repo-configured signing disables in-process dispatch for local commands.
    git(root.path(), &["config", "commit.gpgSign", "true"])?;
    assert!(!can_run_in_process(&command(
        root.path(),
        &["commit", "--allow-empty", "-m", "signed"]
    )));
    Ok(())
}
