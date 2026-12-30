//! Wave 19 Lane 2 CLI fast-dispatch parity tests (PWR-1226 / PWR-1233).

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

type TestResult = Result<(), Box<dyn Error>>;
type CmdOutput = (i32, Vec<u8>, Vec<u8>);

fn rgit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rgit")
}

fn run(bin: &str, dir: &Path, args: &[&str]) -> Result<CmdOutput, Box<dyn Error>> {
    let out = Command::new(bin)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Wave19")
        .env("GIT_AUTHOR_EMAIL", "w19@example.com")
        .env("GIT_COMMITTER_NAME", "Wave19")
        .env("GIT_COMMITTER_EMAIL", "w19@example.com")
        .args(args)
        .output()?;
    Ok((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
}

#[test]
fn fast_parse_cli_parity_and_clap_fallback() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    assert_eq!(run("git", root, &["init", "-q", "-b", "main"])?.0, 0);
    fs::create_dir_all(root.join("sub"))?;
    fs::write(root.join("a.txt"), "hello\n")?;
    fs::write(root.join("sub/b.txt"), "world\n")?;
    assert_eq!(run("git", root, &["add", "-A"])?.0, 0);
    assert_eq!(run("git", root, &["commit", "-q", "-m", "v1"])?.0, 0);
    fs::write(root.join("a.txt"), "hello v2\n")?;
    assert_eq!(run("git", root, &["add", "a.txt"])?.0, 0);
    assert_eq!(run("git", root, &["commit", "-q", "-m", "v2"])?.0, 0);

    for flag in ["--version", "-V"] {
        let (code, out, _) = run(rgit_bin(), root, &[flag])?;
        assert_eq!(code, 0);
        let text = String::from_utf8(out)?;
        assert!(
            text.starts_with("rgit "),
            "unexpected version output: {text}"
        );
    }

    for args in [
        &["ls-files"][..],
        &["ls-files", "-s"][..],
        &["ls-files", "--stage"][..],
        &["ls-files", "-z"][..],
        &["ls-files", "-s", "-z"][..],
        &["status", "--porcelain=v1"][..],
        &["status", "-uno", "--porcelain=v1"][..],
        &["status", "-s"][..],
        &["diff", "--stat"][..],
        &["diff", "--cached", "--stat"][..],
        &["diff", "--name-only"][..],
    ] {
        let (gc, go, _) = run("git", root, args)?;
        let (rc, ro, re) = run(rgit_bin(), root, args)?;
        assert_eq!(
            rc,
            gc,
            "exit mismatch for {args:?}: {}",
            String::from_utf8_lossy(&re)
        );
        assert_eq!(ro, go, "stdout mismatch for {args:?}");
    }

    let (rc, _, re) = run(rgit_bin(), root, &["checkout", "-q", "--detach", "HEAD~1"])?;
    assert_eq!(rc, 0, "checkout failed: {}", String::from_utf8_lossy(&re));
    assert_eq!(fs::read_to_string(root.join("a.txt"))?, "hello\n");
    assert_eq!(run("git", root, &["status", "--porcelain=v1"])?.1, b"");

    fs::write(root.join("c.txt"), "new\n")?;
    let (rc, _, re) = run(rgit_bin(), root, &["add", "-A"])?;
    assert_eq!(rc, 0, "add -A failed: {}", String::from_utf8_lossy(&re));
    assert_eq!(
        run("git", root, &["status", "--porcelain=v1"])?.1,
        b"A  c.txt\n"
    );

    let (rc, _, _) = run(rgit_bin(), root, &["ls-files", "--definitely-unknown-flag"])?;
    assert_eq!(rc, 129);
    let (rc, _, _) = run(rgit_bin(), root, &["diff", "--definitely-unknown-flag"])?;
    assert_eq!(rc, 129);
    let (rc, out, _) = run(rgit_bin(), root, &["ls-files", "--help"])?;
    assert_eq!(rc, 0);
    assert!(!out.is_empty());
    Ok(())
}
