//! Wave 20 Lane 1 CLI parity & release-profile contract tests (`PWR-1237` / `PWR-1238`).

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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("NO_COLOR", "1")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Wave20")
        .env("GIT_AUTHOR_EMAIL", "w20@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wave20")
        .env("GIT_COMMITTER_EMAIL", "w20@example.invalid")
        .args(args)
        .output()?;
    Ok((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
}

#[test]
fn fast_diff_args_histogram_and_flags_match_git() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    assert_eq!(run("git", root, &["init", "-q", "-b", "main"])?.0, 0);
    for i in 0..80 {
        fs::write(
            root.join(format!("f{i:02}.c")),
            format!("int a_{i}(void) {{\n    int x = {i};\n    return x;\n}}\n"),
        )?;
    }
    assert_eq!(run("git", root, &["add", "-A"])?.0, 0);
    assert_eq!(run("git", root, &["commit", "-q", "-m", "v1"])?.0, 0);
    assert_eq!(run("git", root, &["tag", "v1"])?.0, 0);
    for i in 0..80 {
        fs::write(
            root.join(format!("f{i:02}.c")),
            format!(
                "int a_{i}(void) {{\n    int x = {};\n    return x + 1;\n}}\n",
                i + 10
            ),
        )?;
    }
    assert_eq!(run("git", root, &["add", "-A"])?.0, 0);
    assert_eq!(run("git", root, &["commit", "-q", "-m", "v2"])?.0, 0);
    assert_eq!(run("git", root, &["tag", "v2"])?.0, 0);
    assert_eq!(run("git", root, &["repack", "-adq"])?.0, 0);

    let cases: &[&[&str]] = &[
        &["diff", "--diff-algorithm=histogram", "v1", "v2"],
        &["diff", "--diff-algorithm", "histogram", "v1", "v2"],
        &["diff", "--histogram", "v1", "v2"],
        &["diff", "--patience", "v1", "v2"],
        &["diff", "--minimal", "v1", "v2"],
        &["diff", "-U1", "v1", "v2"],
        &["diff", "--unified=0", "v1", "v2"],
        &["diff", "-w", "-b", "--ignore-space-at-eol", "v1", "v2"],
        &["diff", "--full-index", "v1", "v2"],
        &["diff", "--no-abbrev", "--stat", "v1", "v2"],
        &["diff", "--abbrev=10", "--compact-summary", "v1", "v2"],
        &[
            "diff",
            "--no-renames",
            "--diff-algorithm=histogram",
            "v1",
            "v2",
        ],
    ];
    for args in cases {
        let (gc, gout, _) = run("git", root, args)?;
        let (rc, rout, rerr) = run(rgit_bin(), root, args)?;
        assert_eq!(
            rc,
            gc,
            "exit code mismatch for {args:?}: stderr={}",
            String::from_utf8_lossy(&rerr)
        );
        assert_eq!(rout, gout, "stdout mismatch for {args:?}");
    }
    Ok(())
}

#[test]
fn status_uno_ignorecase_and_flat_cli_match_git() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    assert_eq!(run("git", root, &["init", "-q", "-b", "main"])?.0, 0);
    for i in 0..1200 {
        fs::write(root.join(format!("item_{i:04}.txt")), "body\n")?;
    }
    assert_eq!(run("git", root, &["add", "-A"])?.0, 0);
    assert_eq!(run("git", root, &["commit", "-q", "-m", "init"])?.0, 0);
    fs::write(root.join("item_0500.txt"), "edited\n")?;
    fs::remove_file(root.join("item_0999.txt"))?;
    fs::write(root.join("untracked.txt"), "u\n")?;

    let cases: &[&[&str]] = &[
        &["status", "--porcelain=v1"],
        &["status", "--porcelain=v1", "-uno"],
        &["-c", "core.ignorecase=true", "status", "--porcelain=v1"],
        &["status", "--short"],
        &["--no-pager", "status", "--porcelain=v1"],
    ];
    for args in cases {
        let (gc, gout, _) = run("git", root, args)?;
        let (rc, rout, rerr) = run(rgit_bin(), root, args)?;
        assert_eq!(
            rc,
            gc,
            "exit code mismatch for {args:?}: stderr={}",
            String::from_utf8_lossy(&rerr)
        );
        assert_eq!(rout, gout, "stdout mismatch for {args:?}");
    }
    Ok(())
}

#[test]
fn workspace_release_profile_enables_thin_lto_and_symbol_stripping() -> TestResult {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("workspace root")?
        .join("Cargo.toml");
    let text = fs::read_to_string(manifest)?;
    assert!(
        text.contains("[profile.release]"),
        "workspace Cargo.toml must define [profile.release]"
    );
    assert!(
        text.contains("lto = \"thin\""),
        "[profile.release] must enable thin LTO"
    );
    assert!(
        text.contains("strip = \"symbols\""),
        "[profile.release] must strip release symbols"
    );
    Ok(())
}
