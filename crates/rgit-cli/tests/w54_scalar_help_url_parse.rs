//! Differential, scaling, security, and failpoint DST tests for native `scalar`,
//! `help`, and `url-parse` (PWR-996).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::tempdir;

use crate::support::{Result, git};

fn rgit_cmd(cwd: &Path, global_cfg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global_cfg)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    cmd
}

fn rgit_with_global(cwd: &Path, global_cfg: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_cmd(cwd, global_cfg).args(args).output()?)
}

fn cgit_supports_url_parse() -> bool {
    Command::new("git")
        .args(["url-parse", "-c", "host", "https://example.com/a"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 test path: {}", path.display()).into())
}

fn config_path_str(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn create_upstream(dir: &Path, object_format: &str, ref_format: &str) -> Result {
    let parent = dir.parent().ok_or("missing parent")?;
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("missing dir name")?;
    git(
        parent,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            object_format,
            "--ref-format",
            ref_format,
            name,
        ],
    )?;
    fs::write(dir.join("root.txt"), "root content\n")?;
    fs::create_dir_all(dir.join("nested/sub"))?;
    fs::write(dir.join("nested/sub/deep.txt"), "deep content\n")?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-m", "initial commit"])?;
    git(dir, &["checkout", "-b", "topic"])?;
    fs::write(dir.join("topic.txt"), "topic content\n")?;
    git(dir, &["add", "topic.txt"])?;
    git(dir, &["commit", "-m", "topic commit"])?;
    git(dir, &["tag", "v1.0"])?;
    git(dir, &["checkout", "main"])?;
    Ok(())
}

#[test]
fn url_parse_cli_differential_parity_with_cgit() -> Result {
    let tmp = tempdir()?;
    let root = tmp.path();
    let global_cfg = root.join("empty.gitconfig");

    // Deterministic expected (code, stdout, stderr_substr) assertions run on
    // every platform, even when system `git` predates `git url-parse` (< 2.56).
    let cases: &[(&[&str], i32, &str, &str)] = &[
        (
            &[
                "url-parse",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "scheme",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "https\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "user",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "user\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "password",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "pass\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "host",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "example.com\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "port",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "8443\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "path",
                "https://user:pass@example.com:8443/a/b.git?x=1#frag",
            ],
            0,
            "/a/b.git\n",
            "",
        ),
        (
            &["url-parse", "-c", "host", "http://[::1]:8080/path"],
            0,
            "[::1]\n",
            "",
        ),
        (
            &["url-parse", "-c", "port", "http://[::1]:8080/path"],
            0,
            "8080\n",
            "",
        ),
        (
            &["url-parse", "-c", "scheme", "git@github.com:org/repo.git"],
            0,
            "ssh\n",
            "",
        ),
        (
            &["url-parse", "-c", "user", "git@github.com:org/repo.git"],
            0,
            "git\n",
            "",
        ),
        (
            &["url-parse", "-c", "host", "git@github.com:org/repo.git"],
            0,
            "github.com\n",
            "",
        ),
        (
            &["url-parse", "-c", "path", "git@github.com:org/repo.git"],
            0,
            "/org/repo.git\n",
            "",
        ),
        (
            &["url-parse", "-c", "path", "host:~alice/repo.git"],
            0,
            "~alice/repo.git\n",
            "",
        ),
        (
            &["url-parse", "-c", "path", "file:///tmp/repo"],
            0,
            "/tmp/repo\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "host",
                "https://a.com/1",
                "https://b.com/2",
            ],
            0,
            "a.com\nb.com\n",
            "",
        ),
        (
            &["url-parse", "-c", "scheme", "-c", "host", "https://a.com/1"],
            0,
            "a.com\n",
            "",
        ),
        (
            &[
                "url-parse",
                "-c",
                "scheme",
                "--no-component",
                "https://a.com/1",
            ],
            0,
            "",
            "",
        ),
        (
            &["url-parse", "--", "/tmp/local-repo"],
            128,
            "",
            "use 'file:///tmp/local-repo'",
        ),
        (
            &["url-parse", "--", "relative/local-repo"],
            128,
            "",
            "use a 'file://' URL with an absolute path",
        ),
        (
            &["url-parse", "-c", "invalid", "https://a.com/1"],
            128,
            "",
            "invalid git URL component 'invalid'",
        ),
        (
            &["url-parse", "https://example.com:99999/a"],
            128,
            "",
            "invalid port number",
        ),
        (
            &["url-parse", "https://example.com/a%ZZ"],
            128,
            "",
            "invalid %XX escape sequence",
        ),
        (
            &[
                "url-parse",
                "-c",
                "host",
                "https://a.com/1",
                "not-a-url",
                "https://b.com/2",
            ],
            128,
            "a.com\n",
            "'not-a-url' is not a URL",
        ),
    ];

    let has_cgit = cgit_supports_url_parse();
    if !has_cgit {
        eprintln!(
            "SKIP: system git lacks `git url-parse`; verified deterministic CLI expectations only"
        );
    }

    for &(args, expected_code, expected_out, expected_err) in cases {
        let native = rgit_with_global(root, &global_cfg, args)?;
        assert_eq!(
            native.status.code(),
            Some(expected_code),
            "deterministic exit code mismatch for {args:?}: stderr={}",
            String::from_utf8_lossy(&native.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&native.stdout),
            expected_out,
            "deterministic stdout mismatch for {args:?}"
        );
        let stderr = String::from_utf8_lossy(&native.stderr);
        if expected_err.is_empty() {
            assert!(
                stderr.is_empty(),
                "unexpected stderr for {args:?}: {stderr}"
            );
        } else {
            assert!(
                stderr.contains(expected_err),
                "expected stderr containing {expected_err:?} for {args:?}, got {stderr:?}"
            );
        }
        if has_cgit {
            let oracle = Command::new("git")
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &global_cfg)
                .args(args)
                .output()?;
            assert_eq!(
                native.status.code(),
                oracle.status.code(),
                "exit code mismatch for {args:?}"
            );
            assert_eq!(
                native.stdout,
                oracle.stdout,
                "stdout mismatch for {args:?}\nnative={:?}\ncgit={:?}",
                String::from_utf8_lossy(&native.stdout),
                String::from_utf8_lossy(&oracle.stdout)
            );
            assert_eq!(
                native.stderr,
                oracle.stderr,
                "stderr mismatch for {args:?}\nnative={:?}\ncgit={:?}",
                String::from_utf8_lossy(&native.stderr),
                String::from_utf8_lossy(&oracle.stderr)
            );
        }
    }

    // Missing URL operand exits 129.
    let missing = rgit_with_global(root, &global_cfg, &["url-parse"])?;
    assert_eq!(missing.status.code(), Some(129));
    Ok(())
}

#[test]
fn help_cli_modes_guides_and_adr0007_viewer_refusals() -> Result {
    let tmp = tempdir()?;
    let root = tmp.path();
    let global_cfg = root.join("empty.gitconfig");

    // 1. Default `rgit help` prints top-level usage.
    let top = rgit_with_global(root, &global_cfg, &["help"])?;
    assert!(top.status.success());
    let top_text = String::from_utf8(top.stdout)?;
    assert!(top_text.contains("Usage:"));
    assert!(top_text.contains("rgit help -a"));

    // 2. `rgit help -a --no-verbose --no-aliases` aligns 1-to-1 with `list-cmds builtins`.
    let help_flat = rgit_with_global(
        root,
        &global_cfg,
        &["help", "-a", "--no-verbose", "--no-aliases"],
    )?;
    assert!(help_flat.status.success());
    let list_cmds = rgit_with_global(root, &global_cfg, &["--list-cmds=builtins"])?;
    assert!(list_cmds.status.success());
    assert_eq!(help_flat.stdout, list_cmds.stdout);

    // 3. Grouped `rgit help -a` lists all built-ins including scalar, help, url-parse.
    let help_grouped = rgit_with_global(root, &global_cfg, &["help", "-a", "--no-aliases"])?;
    assert!(help_grouped.status.success());
    let grouped_text = String::from_utf8(help_grouped.stdout)?;
    assert!(grouped_text.contains("Main Porcelain Commands"));
    assert!(grouped_text.contains("Low-level Commands / Interrogators"));
    let all_builtins: BTreeSet<String> = String::from_utf8(list_cmds.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    for required in ["scalar", "help", "url-parse", "status", "clone", "commit"] {
        assert!(
            all_builtins.contains(required),
            "missing built-in {required}"
        );
        assert!(
            grouped_text.contains(&format!("   {required}")),
            "help -a missing {required}"
        );
    }

    // 4. Guides listing and built-in guide topics.
    let guides = rgit_with_global(root, &global_cfg, &["help", "-g"])?;
    assert!(guides.status.success());
    let guides_text = String::from_utf8(guides.stdout)?;
    for guide in [
        "attributes",
        "glossary",
        "ignore",
        "pathspec",
        "revisions",
        "rgit-compatibility",
        "workflows",
    ] {
        assert!(guides_text.contains(guide), "help -g missing {guide}");
        let page = rgit_with_global(root, &global_cfg, &["help", guide])?;
        assert!(page.status.success(), "help {guide} failed");
        let page_text = String::from_utf8(page.stdout)?;
        assert!(page_text.contains(&format!("rgit guide: {guide}")));
    }

    // 5. Config keys sorted (`help -c`) and interfaces.
    let cfg = rgit_with_global(root, &global_cfg, &["help", "-c"])?;
    assert!(cfg.status.success());
    let cfg_lines: Vec<String> = String::from_utf8(cfg.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(cfg_lines.contains(&"scalar.repo".to_owned()));
    assert!(cfg_lines.contains(&"core.fsync".to_owned()));
    let mut sorted = cfg_lines.clone();
    sorted.sort();
    assert_eq!(cfg_lines, sorted, "help -c keys must be sorted");

    for flag in ["--user-interfaces", "--developer-interfaces"] {
        let out = rgit_with_global(root, &global_cfg, &["help", flag])?;
        assert!(out.status.success(), "help {flag} failed");
        assert!(!out.stdout.is_empty());
    }

    // 6. Per-command help for implemented commands + non-zero exit for unknown command.
    for cmd in ["status", "scalar", "url-parse", "help", "clone", "diff"] {
        let out = rgit_with_global(root, &global_cfg, &["help", cmd])?;
        assert!(out.status.success(), "help {cmd} failed");
        let text = String::from_utf8(out.stdout)?;
        assert!(text.contains("Usage:"), "help {cmd} missing Usage: {text}");
    }
    let unknown = rgit_with_global(root, &global_cfg, &["help", "no-such-rgit-command"])?;
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no manual entry"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );

    // 7. ADR-0007 explicit refusal of external viewer flags (--man, --web, --info, -m, -w, -i).
    for flag in ["-m", "--man", "-w", "--web", "-i", "--info"] {
        let out = rgit_with_global(root, &global_cfg, &["help", flag, "status"])?;
        assert!(!out.status.success(), "help {flag} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("ADR-0007"),
            "help {flag} must cite ADR-0007: {stderr}"
        );
    }

    // 8. Deterministic n/2n/4n alias scaling probe for `help -a`.
    let mut alias_line_counts = Vec::new();
    for n in [10usize, 20, 40] {
        let cfg_file = root.join(format!("aliases_{n}.gitconfig"));
        let mut text = String::from("[alias]\n");
        for i in 0..n {
            text.push_str(&format!("\ta{i:03} = status\n"));
        }
        fs::write(&cfg_file, text)?;
        let out = rgit_with_global(root, &cfg_file, &["help", "-a", "--no-verbose"])?;
        assert!(out.status.success());
        let lines = String::from_utf8(out.stdout)?.lines().count();
        alias_line_counts.push(lines - all_builtins.len());
    }
    assert_eq!(alias_line_counts, vec![10, 20, 40]);
    Ok(())
}

#[test]
fn scalar_full_lifecycle_across_sha1_sha256_and_files_reftable() -> Result {
    let tmp = tempdir()?;
    let root = dunce::canonicalize(tmp.path())?;

    for (obj_fmt, ref_fmt) in [
        ("sha1", "files"),
        ("sha256", "files"),
        ("sha1", "reftable"),
        ("sha256", "reftable"),
    ] {
        let case = root.join(format!("{obj_fmt}_{ref_fmt}"));
        fs::create_dir_all(&case)?;
        let global_cfg = case.join("global.gitconfig");
        let upstream = case.join("upstream");
        create_upstream(&upstream, obj_fmt, ref_fmt)?;

        // 1. `scalar clone` default: creates `<enlistment>/src` with cone sparse-checkout.
        let enlist1 = case.join("enlist1");
        let out = rgit_with_global(
            &case,
            &global_cfg,
            &[
                "-c",
                &format!("init.defaultRefFormat={ref_fmt}"),
                "scalar",
                "clone",
                "--maintenance=disabled",
                path_str(&upstream)?,
                "enlist1",
            ],
        )?;
        assert!(
            out.status.success(),
            "scalar clone ({obj_fmt}/{ref_fmt}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let src1 = enlist1.join("src");
        assert!(src1.join(".git").exists(), "missing src/.git");
        assert!(
            src1.join("root.txt").exists(),
            "cone sparse should include root file"
        );
        assert!(
            !src1.join("nested/sub/deep.txt").exists(),
            "cone sparse should exclude nested files by default"
        );
        // Verify recommended config and C Git fsck parity!
        git(&src1, &["fsck", "--strict", "--no-dangling"])?;
        assert_eq!(
            git(&src1, &["config", "--local", "--get", "core.fsmonitor"])?.stdout,
            b"false\n"
        );
        assert_eq!(
            git(&src1, &["config", "--local", "--get", "feature.manyFiles"])?.stdout,
            b"true\n"
        );
        assert_eq!(
            git(&src1, &["config", "--local", "--get", "index.threads"])?.stdout,
            b"true\n"
        );
        assert_eq!(
            git(&src1, &["config", "--local", "--get", "pack.useBitmaps"])?.stdout,
            b"false\n"
        );
        assert_eq!(
            git(&src1, &["rev-parse", "--show-object-format"])?.stdout,
            format!("{obj_fmt}\n").as_bytes()
        );
        assert_eq!(
            git(&src1, &["rev-parse", "--show-ref-format"])?.stdout,
            format!("{ref_fmt}\n").as_bytes()
        );

        // 2. `scalar clone --no-src --full-clone --branch topic --single-branch --no-tags`.
        let enlist2 = case.join("enlist2");
        let out2 = rgit_with_global(
            &case,
            &global_cfg,
            &[
                "scalar",
                "-C",
                path_str(&case)?,
                "-c",
                &format!("init.defaultRefFormat={ref_fmt}"),
                "clone",
                "--no-src",
                "--full-clone",
                "--branch",
                "topic",
                "--single-branch",
                "--no-tags",
                "--maintenance=enabled",
                path_str(&upstream)?,
                "enlist2",
            ],
        )?;
        assert!(
            out2.status.success(),
            "scalar clone --full-clone ({obj_fmt}/{ref_fmt}) failed: {}",
            String::from_utf8_lossy(&out2.stderr)
        );
        assert!(enlist2.join(".git").exists());
        assert!(enlist2.join("nested/sub/deep.txt").exists());
        assert!(enlist2.join("topic.txt").exists());
        assert_eq!(
            git(
                &enlist2,
                &["config", "--local", "--get", "remote.origin.tagOpt"]
            )?
            .stdout,
            b"--no-tags\n"
        );
        // Verify `--no-tags` actually omitted upstream tag `v1.0`!
        assert!(
            git(&enlist2, &["tag", "-l"])?.stdout.is_empty(),
            "scalar clone --no-tags must not install remote tags"
        );
        git(&enlist2, &["fsck", "--strict", "--no-dangling"])?;

        // 3. `scalar list` reports both canonicalized paths without duplicates.
        let list = rgit_with_global(&case, &global_cfg, &["scalar", "list"])?;
        assert!(list.status.success());
        let list_lines: Vec<String> = String::from_utf8(list.stdout)?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(list_lines.len(), 2, "expected 2 entries: {list_lines:?}");
        assert_eq!(
            PathBuf::from(&list_lines[0]),
            PathBuf::from(config_path_str(&dunce::canonicalize(&src1)?))
        );
        assert_eq!(
            PathBuf::from(&list_lines[1]),
            PathBuf::from(config_path_str(&dunce::canonicalize(&enlist2)?))
        );

        // 4. `scalar register` duplicate is idempotent.
        let dup = rgit_with_global(
            &case,
            &global_cfg,
            &["scalar", "register", "--no-maintenance", "enlist1"],
        )?;
        assert!(dup.status.success());
        let list_after_dup = rgit_with_global(&case, &global_cfg, &["scalar", "list"])?;
        assert_eq!(String::from_utf8(list_after_dup.stdout)?.lines().count(), 2);

        // 5. `scalar run` native maintenance tasks (`config`, `commit-graph`,
        // `loose-objects`, `incremental-repack`, `pack-refs`, `prefetch`, `all`).
        for task in [
            "config",
            "commit-graph",
            "loose-objects",
            "incremental-repack",
            "pack-refs",
            "prefetch",
            "all",
        ] {
            let run_out =
                rgit_with_global(&case, &global_cfg, &["scalar", "run", task, "enlist2"])?;
            assert!(
                run_out.status.success(),
                "scalar run {task} ({obj_fmt}/{ref_fmt}) failed: {}",
                String::from_utf8_lossy(&run_out.stderr)
            );
        }
        let bad_task =
            rgit_with_global(&case, &global_cfg, &["scalar", "run", "bogus", "enlist2"])?;
        assert!(!bad_task.status.success());

        // 6. `scalar diagnose` produces a `.scalarDiagnostics/git-diagnostics-*.zip`.
        let diag = rgit_with_global(&case, &global_cfg, &["scalar", "diagnose", "enlist1"])?;
        assert!(
            diag.status.success(),
            "scalar diagnose ({obj_fmt}/{ref_fmt}) failed: {}",
            String::from_utf8_lossy(&diag.stderr)
        );
        let diag_dir = enlist1.join(".scalarDiagnostics");
        assert!(diag_dir.is_dir());
        let zips: Vec<_> = fs::read_dir(&diag_dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".zip"))
            .collect();
        assert!(
            !zips.is_empty(),
            "expected diagnostic zip in {}",
            diag_dir.display()
        );

        // 7. `scalar reconfigure -a` re-applies config and prunes stale missing entries
        // (using forward-slash path escaping compatible with Windows gitconfig).
        let mut cfg_contents = fs::read_to_string(&global_cfg)?;
        let missing_dir = case.join("never_existed");
        cfg_contents.push_str(&format!(
            "[scalar]\n\trepo = {}\n",
            config_path_str(&missing_dir)
        ));
        fs::write(&global_cfg, cfg_contents)?;
        let reconf = rgit_with_global(
            &case,
            &global_cfg,
            &["scalar", "reconfigure", "-a", "--maintenance=disable"],
        )?;
        assert!(
            reconf.status.success(),
            "scalar reconfigure -a failed: {}",
            String::from_utf8_lossy(&reconf.stderr)
        );
        assert!(
            String::from_utf8_lossy(&reconf.stderr).contains("removed stale scalar.repo"),
            "{}",
            String::from_utf8_lossy(&reconf.stderr)
        );

        // 8. `scalar delete` safety gates: refuse cwd inside enlistment, refuse
        // trailing-slash symlink, preserve parent when deleting standalone `src`
        // repo, and delete cleanly without following symlinks outside enlistment!
        let outside = case.join("outside_secret");
        fs::create_dir_all(&outside)?;
        fs::write(outside.join("precious.txt"), "keep me\n")?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, src1.join("symlink_escape"))?;
            let link_to_enlist = case.join("link_to_enlist1");
            std::os::unix::fs::symlink(&enlist1, &link_to_enlist)?;
            // Trailing-slash symlink MUST be refused without following into enlist1!
            let trailing = format!("{}/", path_str(&link_to_enlist)?);
            let refuse_sym =
                rgit_with_global(&case, &global_cfg, &["scalar", "delete", &trailing])?;
            assert!(
                !refuse_sym.status.success(),
                "scalar delete with trailing-slash symlink must fail"
            );
            assert!(
                enlist1.exists(),
                "enlist1 must survive refused symlink delete"
            );
            fs::remove_file(&link_to_enlist)?;
        }

        let refuse_cwd = rgit_with_global(
            &src1,
            &global_cfg,
            &["scalar", "delete", path_str(&enlist1)?],
        )?;
        assert_eq!(refuse_cwd.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&refuse_cwd.stderr)
                .contains("refusing to delete current working directory")
        );
        assert!(enlist1.exists());

        let del = rgit_with_global(&case, &global_cfg, &["scalar", "delete", "enlist1"])?;
        assert!(
            del.status.success(),
            "scalar delete failed: {}",
            String::from_utf8_lossy(&del.stderr)
        );
        assert!(!enlist1.exists());
        assert!(
            outside.join("precious.txt").exists(),
            "scalar delete followed symlink outside enlistment!"
        );

        // Standalone repo named `src` under a workspace with sibling files:
        // deleting `workspace/src` must NOT delete `workspace` or its siblings!
        let workspace = case.join("workspace");
        let standalone_src = workspace.join("src");
        fs::create_dir_all(&workspace)?;
        fs::write(workspace.join("sibling.txt"), "do not wipe parent\n")?;
        git(&workspace, &["init", "-b", "main", "src"])?;
        let del_src = rgit_with_global(
            &case,
            &global_cfg,
            &["scalar", "delete", path_str(&standalone_src)?],
        )?;
        assert!(
            del_src.status.success(),
            "scalar delete standalone src failed: {}",
            String::from_utf8_lossy(&del_src.stderr)
        );
        assert!(!standalone_src.exists());
        assert!(
            workspace.join("sibling.txt").exists(),
            "scalar delete wiped parent directory of standalone src repo!"
        );

        // 9. `scalar unregister` removes enlist2 cleanly.
        let unreg = rgit_with_global(&case, &global_cfg, &["scalar", "unregister", "enlist2"])?;
        assert!(unreg.status.success());
        let final_list = rgit_with_global(&case, &global_cfg, &["scalar", "list"])?;
        assert!(final_list.stdout.is_empty());
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn scalar_failpoint_dst_crash_recovery() -> Result {
    let tmp = tempdir()?;
    let root = dunce::canonicalize(tmp.path())?;
    let global_cfg = root.join("global.gitconfig");
    let upstream = root.join("upstream");
    create_upstream(&upstream, "sha1", "files")?;

    // 1. Crash cuts during `scalar clone` (`scalar.clone-before-config`, `scalar.clone-before-register`).
    for (idx, fp) in ["scalar.clone-before-config", "scalar.clone-before-register"]
        .iter()
        .enumerate()
    {
        let enlist = root.join(format!("crash_clone_{idx}"));
        let mut cmd = rgit_cmd(&root, &global_cfg);
        cmd.env("RGIT_FAILPOINT", format!("{fp}:error")).args([
            "scalar",
            "clone",
            "--no-maintenance",
            path_str(&upstream)?,
            &format!("crash_clone_{idx}"),
        ]);
        let out = cmd.output()?;
        assert!(!out.status.success(), "{fp} should inject error");
        // Global config must NOT have a partial/corrupt registration or stale lockfile!
        assert!(!root.join("global.gitconfig.lock").exists());
        let list = rgit_with_global(&root, &global_cfg, &["scalar", "list"])?;
        assert!(
            list.stdout.is_empty(),
            "{fp}: global scalar.repo leaked registration before publish"
        );
        // Cloned repo itself must remain valid and fsck-clean and recoverable via `scalar register`!
        let src = enlist.join("src");
        git(&src, &["fsck", "--strict", "--no-dangling"])?;
        let recover = rgit_with_global(
            &root,
            &global_cfg,
            &["scalar", "register", "--no-maintenance", path_str(&enlist)?],
        )?;
        assert!(
            recover.status.success(),
            "recovery register failed after {fp}"
        );
        // Clean up registration for next cut.
        let unreg = rgit_with_global(
            &root,
            &global_cfg,
            &["scalar", "unregister", path_str(&enlist)?],
        )?;
        assert!(unreg.status.success());
    }

    // 2. Crash cuts during `register`, `reconfigure`, `delete`.
    let enlist = root.join("crash_ops");
    let clone_ok = rgit_with_global(
        &root,
        &global_cfg,
        &[
            "scalar",
            "clone",
            "--no-maintenance",
            "--no-src",
            path_str(&upstream)?,
            "crash_ops",
        ],
    )?;
    assert!(clone_ok.status.success());

    // Failpoint on `reconfigure`: original repo config remains intact and lock-free.
    let mut cmd = rgit_cmd(&root, &global_cfg);
    cmd.env("RGIT_FAILPOINT", "scalar.reconfigure-before-write:error")
        .args(["scalar", "reconfigure", "crash_ops"]);
    assert!(!cmd.output()?.status.success());
    assert!(!enlist.join(".git/config.lock").exists());
    git(&enlist, &["fsck", "--strict", "--no-dangling"])?;

    // Failpoint `scalar.delete-before-unregister`: enlistment & registration BOTH remain intact.
    let mut cmd = rgit_cmd(&root, &global_cfg);
    cmd.env("RGIT_FAILPOINT", "scalar.delete-before-unregister:error")
        .args(["scalar", "delete", "crash_ops"]);
    assert!(!cmd.output()?.status.success());
    assert!(enlist.exists());
    let list = rgit_with_global(&root, &global_cfg, &["scalar", "list"])?;
    assert!(!list.stdout.is_empty());

    // Failpoint `scalar.delete-before-remove`: unregistered BEFORE directory removal (never leaves
    // a dangling registered path pointing at a half-deleted directory), and retry deletes cleanly!
    let mut cmd = rgit_cmd(&root, &global_cfg);
    cmd.env("RGIT_FAILPOINT", "scalar.delete-before-remove:error")
        .args(["scalar", "delete", "crash_ops"]);
    assert!(!cmd.output()?.status.success());
    let list_after_cut = rgit_with_global(&root, &global_cfg, &["scalar", "list"])?;
    assert!(list_after_cut.stdout.is_empty());
    assert!(enlist.exists());

    // Retry delete succeeds cleanly.
    let retry = rgit_with_global(&root, &global_cfg, &["scalar", "delete", "crash_ops"])?;
    assert!(retry.status.success());
    assert!(!enlist.exists());
    Ok(())
}
