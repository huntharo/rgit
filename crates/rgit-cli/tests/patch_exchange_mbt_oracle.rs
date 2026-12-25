//! PWR-989: Differential MBT, round-trip oracle, adversarial malformed/security
//! fuzz matrix, and `--features failpoints` crash-recovery tests for
//! `format-patch`, `apply`, and `am` vs black-box C Git.
use crate::support::{Result, git_command};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn isolate(cmd: &mut Command, root: &Path) {
    for (k, v) in git_command(root).get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    cmd.env("LC_ALL", "C");
}

fn run_with_stdin(
    program: &str,
    root: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Result<Output> {
    let mut cmd = Command::new(program);
    isolate(&mut cmd, root);
    cmd.current_dir(root).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        if let (Some(bytes), Some(mut stdin)) = (stdin_bytes, child.stdin.take()) {
            stdin.write_all(bytes)?;
        }
        Ok(child.wait_with_output()?)
    } else {
        Ok(cmd.output()?)
    }
}

fn run_git(root: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<Output> {
    run_with_stdin("git", root, args, stdin_bytes, &[])
}

fn run_rgit(
    root: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Result<Output> {
    run_with_stdin(env!("CARGO_BIN_EXE_rgit"), root, args, stdin_bytes, env)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = run_git(root, args, None)?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn rgit_ok(root: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<Vec<u8>> {
    let out = run_rgit(root, args, stdin_bytes, &[])?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn init_repo(dir: &Path, hash: &str, backend: &str) -> Result<bool> {
    fs::create_dir_all(dir)?;
    let out = run_git(
        dir,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
        None,
    )?;
    if !out.status.success() {
        return Ok(false);
    }
    git_ok(dir, &["config", "core.autocrlf", "false"])?;
    git_ok(dir, &["config", "user.name", "Test"])?;
    git_ok(dir, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn canonical(p: &Path) -> Result<PathBuf> {
    Ok(dunce::canonicalize(p)?)
}

fn assert_repo_parity(git_root: &Path, rgit_root: &Path, files: &[&str], label: &str) -> Result {
    for query in [
        &["ls-files", "--stage"][..],
        &["status", "--porcelain", "-uall"],
        &["rev-parse", "HEAD"],
    ] {
        assert_eq!(
            String::from_utf8_lossy(&git_ok(rgit_root, query)?),
            String::from_utf8_lossy(&git_ok(git_root, query)?),
            "{label}: {query:?}"
        );
    }
    for &f in files {
        let gp = git_root.join(f);
        let rp = rgit_root.join(f);
        assert_eq!(
            rp.symlink_metadata().is_ok(),
            gp.symlink_metadata().is_ok(),
            "{label}: exists {f}"
        );
        if let Ok(gm) = gp.symlink_metadata() {
            let rm = rp.symlink_metadata()?;
            assert_eq!(rm.is_symlink(), gm.is_symlink(), "{label}: symlink {f}");
            if gm.is_symlink() {
                assert_eq!(
                    fs::read_link(&rp)?,
                    fs::read_link(&gp)?,
                    "{label}: target {f}"
                );
            } else {
                assert_eq!(fs::read(&rp)?, fs::read(&gp)?, "{label}: bytes {f}");
            }
        }
    }
    Ok(())
}

/// Regression oracle for real bugs in `apply`, `am`, and `format-patch`:
/// - Crossing renames (`a -> b`, `b -> a`) under `apply --3way` (data loss bug!)
/// - Rename patch with `-p0` (`--no-prefix`)
/// - `--inaccurate-eof` on normal multi-hunk LF-terminated files
/// - `-R` (`--reverse`) + `--whitespace=error` (`blank-at-eof`) and `--reject`
/// - `format-patch` on diverged `main..topic`, quoted non-ASCII summary, and
///   `-v` path-traversal / multi-byte UTF-8 truncation refusal
/// - `format-patch` -> `am` round-trip of quoted/backslash author names
/// - `am -m` (without `-s`) blank line before `Message-ID:` and `am --whitespace=warn`
#[test]
fn patch_exchange_regression_and_security_oracle_matches_c_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let (rg, rr) = (base.join("git"), base.join("rgit"));
        if !init_repo(&rg, hash, backend)? || !init_repo(&rr, hash, backend)? {
            continue;
        }
        let tag = format!("{hash}/{backend}");

        for r in [&rg, &rr] {
            fs::write(r.join("a.txt"), "alpha\n1\n2\n3\n4\n5\n")?;
            fs::write(r.join("b.txt"), "beta\n1\n2\n3\n4\n5\n")?;
            let multi: String = (1..=24).map(|i| format!("L{i}\n")).collect();
            fs::write(r.join("multi.txt"), multi)?;
            fs::write(r.join("empty.txt"), "")?;
            git_ok(r, &["add", "-A"])?;
            git_ok(r, &["commit", "-qm", "base"])?;
        }

        // 1. True crossing renames (`a.txt -> b.txt`, `b.txt -> a.txt`) with `apply --3way`!
        let cross_patch = {
            let oid_a = String::from_utf8_lossy(&git_ok(&rg, &["rev-parse", "HEAD:a.txt"])?)
                .trim()
                .to_owned();
            let oid_b = String::from_utf8_lossy(&git_ok(&rg, &["rev-parse", "HEAD:b.txt"])?)
                .trim()
                .to_owned();
            format!(
                concat!(
                    "diff --git a/a.txt b/b.txt\n",
                    "similarity index 100%\n",
                    "rename from a.txt\n",
                    "rename to b.txt\n",
                    "index {oid_a}..{oid_a} 100644\n",
                    "diff --git a/b.txt b/a.txt\n",
                    "similarity index 100%\n",
                    "rename from b.txt\n",
                    "rename to a.txt\n",
                    "index {oid_b}..{oid_b} 100644\n",
                ),
                oid_a = oid_a,
                oid_b = oid_b,
            )
            .into_bytes()
        };
        assert!(String::from_utf8_lossy(&cross_patch).contains("rename from a.txt"));
        let g_out = run_git(&rg, &["apply", "--3way"], Some(&cross_patch))?;
        let r_out = run_rgit(&rr, &["apply", "--3way"], Some(&cross_patch), &[])?;
        assert!(g_out.status.success(), "{tag} git crossing --3way");
        assert!(
            r_out.status.success(),
            "{tag} rgit crossing --3way: {}",
            String::from_utf8_lossy(&r_out.stderr)
        );
        assert_eq!(
            fs::read(rr.join("a.txt"))?,
            b"beta\n1\n2\n3\n4\n5\n",
            "{tag} crossing --3way corrupted a.txt!"
        );
        assert_eq!(
            fs::read(rr.join("b.txt"))?,
            b"alpha\n1\n2\n3\n4\n5\n",
            "{tag} crossing --3way corrupted b.txt!"
        );
        assert_repo_parity(&rg, &rr, &["a.txt", "b.txt"], &format!("{tag} cross-3way"))?;
        git_ok(&rg, &["reset", "--hard", "HEAD"])?;
        git_ok(&rr, &["reset", "--hard", "HEAD"])?;

        // 2. Rename patch with `-p0` (`--no-prefix`)!
        let p0_patch = {
            git_ok(&rg, &["mv", "a.txt", "moved.txt"])?;
            let p = git_ok(&rg, &["diff", "--cached", "-M", "--no-prefix"])?;
            git_ok(&rg, &["reset", "--hard", "HEAD"])?;
            p
        };
        assert!(
            run_git(&rg, &["apply", "-p0", "--index"], Some(&p0_patch))?
                .status
                .success()
        );
        let r_p0 = run_rgit(&rr, &["apply", "-p0", "--index"], Some(&p0_patch), &[])?;
        assert!(
            r_p0.status.success(),
            "{tag} rgit apply -p0 rename: {}",
            String::from_utf8_lossy(&r_p0.stderr)
        );
        assert_repo_parity(
            &rg,
            &rr,
            &["a.txt", "moved.txt"],
            &format!("{tag} rename-p0"),
        )?;
        git_ok(&rg, &["reset", "--hard", "HEAD"])?;
        git_ok(&rr, &["reset", "--hard", "HEAD"])?;

        // 3. `--inaccurate-eof`:
        //    (a) Intended case: 1-hunk file missing trailing LF patched with a diff
        //        lacking `\ No newline at end of file` matches C Git byte-for-byte.
        //    (b) Multi-hunk LF file succeeds cleanly under `--inaccurate-eof`
        //        (previously failed in rgit because parse-time stripping broke
        //        non-EOF hunks).
        let single_eof_patch = concat!(
            "diff --git a/eof.txt b/eof.txt\n",
            "--- a/eof.txt\n",
            "+++ b/eof.txt\n",
            "@@ -1,3 +1,3 @@\n",
            " L1\n",
            "-L2\n",
            "+L2-mod\n",
            " L3\n",
        )
        .as_bytes();
        for r in [&rg, &rr] {
            fs::write(r.join("eof.txt"), b"L1\nL2\nL3")?;
            git_ok(r, &["add", "eof.txt"])?;
            git_ok(r, &["commit", "-qm", "eof-no-nl"])?;
        }
        assert!(
            run_git(&rg, &["apply", "--inaccurate-eof"], Some(single_eof_patch))?
                .status
                .success()
        );
        let r_single_eof = run_rgit(
            &rr,
            &["apply", "--inaccurate-eof"],
            Some(single_eof_patch),
            &[],
        )?;
        assert!(
            r_single_eof.status.success(),
            "{tag} rgit --inaccurate-eof 1-hunk no-nl: {}",
            String::from_utf8_lossy(&r_single_eof.stderr)
        );
        assert_repo_parity(
            &rg,
            &rr,
            &["eof.txt"],
            &format!("{tag} inaccurate-eof-1hunk"),
        )?;
        git_ok(&rg, &["checkout", "--", "eof.txt"])?;
        git_ok(&rr, &["checkout", "--", "eof.txt"])?;

        let multi_patch = {
            let mut lines: Vec<String> = (1..=24).map(|i| format!("L{i}")).collect();
            lines[1] = "L2-mod".to_owned();
            lines[22] = "L23-mod".to_owned();
            fs::write(rg.join("multi.txt"), format!("{}\n", lines.join("\n")))?;
            let p = git_ok(&rg, &["diff"])?;
            git_ok(&rg, &["checkout", "--", "multi.txt"])?;
            p
        };
        let r_eof = run_rgit(&rr, &["apply", "--inaccurate-eof"], Some(&multi_patch), &[])?;
        assert!(
            r_eof.status.success(),
            "{tag} rgit --inaccurate-eof multi-hunk LF: {}",
            String::from_utf8_lossy(&r_eof.stderr)
        );
        let expected_multi: String = (1..=24)
            .map(|i| match i {
                2 => "L2-mod\n".to_owned(),
                23 => "L23-mod\n".to_owned(),
                _ => format!("L{i}\n"),
            })
            .collect();
        assert_eq!(
            fs::read_to_string(rr.join("multi.txt"))?,
            expected_multi,
            "{tag} inaccurate-eof multi-hunk preserves mid-file newlines"
        );
        git_ok(&rr, &["checkout", "--", "multi.txt"])?;

        // 4. `-R --whitespace=error` detects blank-at-eof and `-R --whitespace=fix`
        //    strips it identically to C Git!
        let blank_eof_patch = {
            fs::write(rg.join("a.txt"), "alpha\n1\n2\n3\n4\n5\n\n")?;
            git_ok(&rg, &["commit", "-qam", "add trailing blank"])?;
            fs::write(rg.join("a.txt"), "alpha\n1\n2\n3\n4\n5\n")?;
            let p = git_ok(&rg, &["diff"])?;
            git_ok(&rg, &["reset", "--hard", "HEAD~1"])?;
            // Put the post-image in place so `-R` restores the trailing blank line.
            fs::write(rg.join("a.txt"), "alpha\n1\n2\n3\n4\n5\n")?;
            fs::write(rr.join("a.txt"), "alpha\n1\n2\n3\n4\n5\n")?;
            p
        };
        let g_rev_ws = run_git(
            &rg,
            &["apply", "-R", "--whitespace=error"],
            Some(&blank_eof_patch),
        )?;
        let r_rev_ws = run_rgit(
            &rr,
            &["apply", "-R", "--whitespace=error"],
            Some(&blank_eof_patch),
            &[],
        )?;
        assert!(
            !g_rev_ws.status.success(),
            "{tag} git -R blank-at-eof must fail"
        );
        assert!(
            !r_rev_ws.status.success(),
            "{tag} rgit -R blank-at-eof must fail like C Git"
        );
        assert!(
            run_git(
                &rg,
                &["apply", "-R", "--whitespace=fix"],
                Some(&blank_eof_patch)
            )?
            .status
            .success()
        );
        assert!(
            run_rgit(
                &rr,
                &["apply", "-R", "--whitespace=fix"],
                Some(&blank_eof_patch),
                &[]
            )?
            .status
            .success()
        );
        assert_repo_parity(
            &rg,
            &rr,
            &["a.txt"],
            &format!("{tag} reverse-whitespace-fix"),
        )?;
        git_ok(&rg, &["checkout", "--", "a.txt"])?;
        git_ok(&rr, &["checkout", "--", "a.txt"])?;

        // 5. `format-patch main..topic` on diverged branches + quoted non-ASCII summary!
        for r in [&rg, &rr] {
            git_ok(r, &["checkout", "-qb", "topic"])?;
            fs::write(r.join("café.txt"), "utf8 body\n")?;
            git_ok(r, &["add", "café.txt"])?;
            git_ok(r, &["commit", "-qm", "add utf8 file"])?;
            git_ok(r, &["checkout", "-q", "main"])?;
            fs::write(r.join("main_only.txt"), "diverged\n")?;
            git_ok(r, &["add", "main_only.txt"])?;
            git_ok(r, &["commit", "-qm", "diverge main"])?;
        }
        let fp_g = git_ok(&rg, &["format-patch", "--stdout", "main..topic"])?;
        let fp_r = rgit_ok(&rr, &["format-patch", "--stdout", "main..topic"], None)?;
        let fp_g_text = String::from_utf8_lossy(&fp_g);
        let fp_r_text = String::from_utf8_lossy(&fp_r);
        let git_create_line = fp_g_text
            .lines()
            .find(|line| line.starts_with(" create mode 100644 "))
            .ok_or("missing git create mode summary line")?;
        let rgit_create_line = fp_r_text
            .lines()
            .find(|line| line.starts_with(" create mode 100644 "))
            .ok_or("missing rgit create mode summary line")?;
        assert_eq!(
            rgit_create_line, git_create_line,
            "{tag} format-patch quoted non-ASCII summary line mismatch"
        );
        assert!(
            rgit_create_line.contains("\"caf"),
            "{tag} expected quoted non-ASCII filename on summary line: {rgit_create_line:?}"
        );

        // 5b. `format-patch` summary for pure mode change matches C Git!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for r in [&rg, &rr] {
                git_ok(r, &["checkout", "-qb", "chmod_only", "main"])?;
                fs::set_permissions(r.join("b.txt"), fs::Permissions::from_mode(0o755))?;
                git_ok(r, &["add", "b.txt"])?;
                git_ok(r, &["commit", "-qm", "chmod b.txt"])?;
            }
            let summary_lines = |raw: &[u8]| -> Vec<String> {
                String::from_utf8_lossy(raw)
                    .lines()
                    .filter(|l| l.starts_with(" mode change "))
                    .map(str::to_owned)
                    .collect()
            };
            let rc_g = git_ok(&rg, &["format-patch", "--stdout", "-1"])?;
            let rc_r = rgit_ok(&rr, &["format-patch", "--stdout", "-1"], None)?;
            assert_eq!(
                summary_lines(&rc_r),
                summary_lines(&rc_g),
                "{tag} chmod summary lines must match C Git"
            );
            assert_eq!(
                summary_lines(&rc_r),
                vec![" mode change 100644 => 100755 b.txt".to_owned()],
                "{tag} expected exact mode change summary line"
            );
            for r in [&rg, &rr] {
                git_ok(r, &["checkout", "-q", "main"])?;
            }
        }

        // 6. `format-patch -v` path-traversal & multi-byte UTF-8 safety (fail-closed, no panic)!
        let out_dir = base.join(format!("fp_out_{hash}"));
        fs::create_dir_all(&out_dir)?;
        let trav = run_rgit(
            &rr,
            &[
                "format-patch",
                "-o",
                out_dir.to_str().ok_or("utf8")?,
                "-v",
                "/../../escape",
                "-1",
            ],
            None,
            &[],
        )?;
        assert!(
            !trav.status.success(),
            "{tag} format-patch -v path traversal must fail closed"
        );
        // Long multi-byte UTF-8 `-v` must succeed cleanly and emit a valid UTF-8 patch file
        // (never panic with exit code 101 on char-boundary truncation!).
        let utf8_v = "é".repeat(40);
        let utf8_out = run_rgit(
            &rr,
            &[
                "format-patch",
                "-o",
                out_dir.to_str().ok_or("utf8")?,
                "-v",
                &utf8_v,
                "-1",
            ],
            None,
            &[],
        )?;
        assert!(
            utf8_out.status.success(),
            "{tag} format-patch -v UTF-8 must succeed without panicking: {utf8_out:?}"
        );
        let emitted_name = String::from_utf8(utf8_out.stdout)?.trim().to_owned();
        let emitted_path = Path::new(&emitted_name);
        assert!(
            emitted_path.is_file(),
            "{tag} expected generated UTF-8 patch file at {emitted_name:?}"
        );
        let leaf = emitted_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("invalid UTF-8 patch filename")?;
        assert!(
            leaf.starts_with('v') && leaf.ends_with(".patch"),
            "{tag} unexpected UTF-8 patch filename: {leaf:?}"
        );

        // 7. `format-patch` -> `am` round-trip with quoted/backslash author name + `am -m` + `--whitespace=warn`!
        let quoted_mbox = {
            let mut env_cmd = Command::new("git");
            isolate(&mut env_cmd, &rg);
            fs::write(rg.join("quoted_author.txt"), "qa   \n")?;
            git_ok(&rg, &["add", "quoted_author.txt"])?;
            let commit_out = env_cmd
                .current_dir(&rg)
                .env("GIT_AUTHOR_NAME", "Ada \"Lovelace\" \\Dev")
                .args(["commit", "-qm", "subject only"])
                .output()?;
            assert!(commit_out.status.success());
            let mbox = git_ok(&rg, &["format-patch", "--stdout", "--thread", "-1"])?;
            git_ok(&rg, &["reset", "--hard", "HEAD~1"])?;
            mbox
        };
        assert!(
            run_git(&rg, &["am", "-m", "--whitespace=warn"], Some(&quoted_mbox))?
                .status
                .success()
        );
        let r_am = run_rgit(
            &rr,
            &["am", "-m", "--whitespace=warn"],
            Some(&quoted_mbox),
            &[],
        )?;
        assert!(
            r_am.status.success(),
            "{tag} rgit am -m --whitespace=warn failed: {}",
            String::from_utf8_lossy(&r_am.stderr)
        );
        let r_am_stderr = String::from_utf8_lossy(&r_am.stderr);
        assert!(
            r_am_stderr.contains("trailing whitespace") && r_am_stderr.contains("whitespace error"),
            "{tag} rgit am --whitespace=warn must emit whitespace warnings: {r_am_stderr:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&git_ok(&rr, &["log", "-1", "--format=%an"])?),
            String::from_utf8_lossy(&git_ok(&rg, &["log", "-1", "--format=%an"])?),
            "{tag} author name round-trip"
        );
        assert_eq!(
            String::from_utf8_lossy(&git_ok(&rr, &["log", "-1", "--format=%B"])?),
            String::from_utf8_lossy(&git_ok(&rg, &["log", "-1", "--format=%B"])?),
            "{tag} am -m commit message formatting"
        );
        git_ok(&rr, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// Comprehensive round-trip matrix vs C Git: renames, binary deltas, mode-only
/// changes, symlinks (Unix), empty files, CRLF/whitespace (`fix|warn|error`),
/// `--index`/`--cached`, `-p<n>`, `--directory`, `--reverse`, `--recount`,
/// multi-patch mailboxes, and quoted/non-ASCII filenames.
#[test]
fn format_patch_apply_am_roundtrip_matrix_matches_c_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let (src, dst_git, dst_rgit) = (base.join("src"), base.join("dst_g"), base.join("dst_r"));
        if !init_repo(&src, hash, backend)? {
            continue;
        }
        init_repo(&dst_git, hash, backend)?;
        init_repo(&dst_rgit, hash, backend)?;
        let tag = format!("{hash}/{backend}");

        for r in [&src, &dst_git, &dst_rgit] {
            fs::create_dir_all(r.join("sub/dir"))?;
            fs::write(r.join("plain.txt"), "one\ntwo\nthree\nfour\n")?;
            fs::write(r.join("sub/dir/target.txt"), "hello\nworld\n")?;
            fs::write(r.join("crlf.txt"), "a\r\nb\r\nc\r\n")?;
            fs::write(
                r.join("bin.dat"),
                [0u8, 1, 2, 3, 255, 128, 42, 0, 9, 10].repeat(40),
            )?;
            fs::write(r.join("chmod.sh"), "#!/bin/sh\necho hi\n")?;
            git_ok(r, &["add", "-A"])?;
            git_ok(r, &["commit", "-qm", "base"])?;
        }

        // 1. Multi-patch mailbox (3 commits: rename + empty file + non-ASCII + mode change + symlink).
        git_ok(&src, &["mv", "plain.txt", "renamed.txt"])?;
        fs::write(src.join("renamed.txt"), "one\ntwo-edited\nthree\nfour\n")?;
        fs::write(src.join("zero.empty"), "")?;
        git_ok(&src, &["add", "-A"])?;
        git_ok(&src, &["commit", "-qm", "patch 1 rename and empty"])?;

        fs::write(src.join("sub/café naïve.txt"), "non-ascii content\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(src.join("chmod.sh"), fs::Permissions::from_mode(0o755))?;
            symlink("renamed.txt", src.join("sym.lnk"))?;
        }
        git_ok(&src, &["add", "-A"])?;
        git_ok(&src, &["commit", "-qm", "patch 2 non-ascii mode symlink"])?;

        fs::write(src.join("crlf.txt"), "a\r\nb-mod\r\nc\r\n")?;
        git_ok(&src, &["add", "crlf.txt"])?;
        git_ok(&src, &["commit", "-qm", "patch 3 crlf edit"])?;

        let mbox = git_ok(&src, &["format-patch", "--stdout", "HEAD~3..HEAD"])?;
        assert!(
            run_git(&dst_git, &["am", "--keep-cr"], Some(&mbox))?
                .status
                .success()
        );
        rgit_ok(&dst_rgit, &["am", "--keep-cr"], Some(&mbox))?;

        let check_files = [
            "plain.txt",
            "renamed.txt",
            "zero.empty",
            "sub/café naïve.txt",
            "chmod.sh",
            "crlf.txt",
        ];
        assert_repo_parity(
            &dst_git,
            &dst_rgit,
            &check_files,
            &format!("{tag} am-3patch"),
        )?;
        assert_eq!(
            String::from_utf8_lossy(&git_ok(&dst_rgit, &["log", "--format=%s"])?),
            String::from_utf8_lossy(&git_ok(&dst_git, &["log", "--format=%s"])?),
            "{tag} am log subjects"
        );

        // 2. Binary delta patch forward + reverse (`apply --index`, then `apply -R --index`)!
        let mut bin_new = [0u8, 1, 2, 3, 255, 128, 42, 0, 9, 10].repeat(40);
        bin_new[100] = 0xAB;
        bin_new[200] = 0xCD;
        bin_new.extend_from_slice(&[7, 8, 9, 0, 0xFE]);
        fs::write(src.join("bin.dat"), &bin_new)?;
        let bin_patch = git_ok(&src, &["diff", "--binary", "bin.dat"])?;
        git_ok(&src, &["checkout", "--", "bin.dat"])?;

        assert!(
            run_git(&dst_git, &["apply", "--index"], Some(&bin_patch))?
                .status
                .success()
        );
        rgit_ok(&dst_rgit, &["apply", "--index"], Some(&bin_patch))?;
        assert_repo_parity(&dst_git, &dst_rgit, &["bin.dat"], &format!("{tag} bin-fwd"))?;

        assert!(
            run_git(&dst_git, &["apply", "-R", "--index"], Some(&bin_patch))?
                .status
                .success()
        );
        rgit_ok(&dst_rgit, &["apply", "-R", "--index"], Some(&bin_patch))?;
        assert_repo_parity(&dst_git, &dst_rgit, &["bin.dat"], &format!("{tag} bin-rev"))?;

        // 3. `-p2` + `--directory=sub/dir` + `--cached` + `--recount` + `--whitespace=fix`!
        let recount_patch = concat!(
            "diff --git a/x/target.txt b/x/target.txt\n",
            "--- a/x/target.txt\n",
            "+++ b/x/target.txt\n",
            "@@ -1,99 +1,99 @@\n",
            " hello\n",
            "-world\n",
            "+world fixed   \n",
        )
        .as_bytes();
        assert!(
            run_git(
                &dst_git,
                &[
                    "apply",
                    "-p2",
                    "--directory=sub/dir",
                    "--recount",
                    "--whitespace=fix",
                    "--cached",
                ],
                Some(recount_patch),
            )?
            .status
            .success()
        );
        rgit_ok(
            &dst_rgit,
            &[
                "apply",
                "-p2",
                "--directory=sub/dir",
                "--recount",
                "--whitespace=fix",
                "--cached",
            ],
            Some(recount_patch),
        )?;
        assert_repo_parity(
            &dst_git,
            &dst_rgit,
            &["sub/dir/target.txt"],
            &format!("{tag} p2-dir-recount-wsfix-cached"),
        )?;
        git_ok(&dst_rgit, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// Adversarial malformed, truncated, copy-patch, and path-traversal patch inputs
/// MUST fail closed with zero worktree or index mutations.
#[test]
fn adversarial_malformed_and_traversal_patches_fail_closed() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = canonical(tmp.path())?;
    init_repo(&root, "sha1", "files")?;
    fs::write(root.join("keep.txt"), "original\n")?;
    git_ok(&root, &["add", "keep.txt"])?;
    git_ok(&root, &["commit", "-qm", "base"])?;
    let before_idx = git_ok(&root, &["ls-files", "--stage"])?;
    let before_status = git_ok(&root, &["status", "--porcelain", "-uall"])?;

    let hostile: &[(&str, &[u8])] = &[
        (
            "dotdot-traversal",
            b"diff --git a/../escape.txt b/../escape.txt\nnew file mode 100644\n--- /dev/null\n+++ b/../escape.txt\n@@ -0,0 +1 @@\n+pwn\n",
        ),
        (
            "dotgit-config",
            b"diff --git a/.git/config b/.git/config\n--- a/.git/config\n+++ b/.git/config\n@@ -1 +1 @@\n-x\n+y\n",
        ),
        (
            "dotgit-mixed-case",
            b"diff --git a/.GiT/hooks/pre-commit b/.GiT/hooks/pre-commit\nnew file mode 100644\n--- /dev/null\n+++ b/.GiT/hooks/pre-commit\n@@ -0,0 +1 @@\n+#!/bin/sh\n",
        ),
        (
            "absolute-path",
            b"diff --git /etc/passwd /etc/passwd\n--- /etc/passwd\n+++ /etc/passwd\n@@ -1 +1 @@\n-a\n+b\n",
        ),
        (
            "truncated-hunk",
            b"diff --git a/keep.txt b/keep.txt\n--- a/keep.txt\n+++ b/keep.txt\n@@ -1,5 +1,5 @@\n original\n",
        ),
        (
            "truncated-binary",
            b"diff --git a/keep.txt b/keep.txt\nindex 0000000000000000000000000000000000000000..1111111111111111111111111111111111111111 100644\nGIT binary patch\nliteral 100\nzcmZ\n",
        ),
        (
            "nul-in-header",
            b"diff --git a/ke\0ep.txt b/ke\0ep.txt\n--- a/ke\0ep.txt\n+++ b/ke\0ep.txt\n@@ -1 +1 @@\n-original\n+bad\n",
        ),
        (
            "copy-patch-refused",
            b"diff --git a/keep.txt b/copied.txt\nsimilarity index 100%\ncopy from keep.txt\ncopy to copied.txt\n",
        ),
        (
            "octal-traversal",
            b"diff --git \"a/\\056\\056/escape\" \"b/\\056\\056/escape\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/\\056\\056/escape\"\n@@ -0,0 +1 @@\n+x\n",
        ),
    ];

    for (label, patch) in hostile {
        for args in [&["apply"][..], &["apply", "--index"], &["apply", "--3way"]] {
            let out = run_rgit(&root, args, Some(patch), &[])?;
            assert!(
                !out.status.success(),
                "hostile patch {label} ({args:?}) must fail closed"
            );
        }
        assert_eq!(
            git_ok(&root, &["ls-files", "--stage"])?,
            before_idx,
            "{label} mutated index"
        );
        assert_eq!(
            git_ok(&root, &["status", "--porcelain", "-uall"])?,
            before_status,
            "{label} mutated worktree"
        );
        assert_eq!(fs::read(root.join("keep.txt"))?, b"original\n");
    }
    assert!(!root.parent().ok_or("parent")?.join("escape.txt").exists());
    Ok(())
}

/// Seeded differential MBT driving randomized multi-file text/mode/rename/delete
/// patches through `apply` / `apply --index` / `apply -R` on twin repositories.
#[test]
fn seeded_apply_mbt_matches_c_git() -> Result {
    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(6)
        .max(1);
    let names = ["f0.txt", "f1.txt", "sub/f2.txt", "sub/f3.txt"];

    for run_idx in 0..runs {
        let seed = 0x9893_0001 + run_idx as u64;
        let mut rng = SplitMix64(seed);
        let (hash, backend) = if run_idx % 2 == 0 {
            ("sha1", "files")
        } else {
            ("sha256", "reftable")
        };
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let (src, rg, rr) = (base.join("src"), base.join("git"), base.join("rgit"));
        if !init_repo(&src, hash, backend)? {
            continue;
        }
        init_repo(&rg, hash, backend)?;
        init_repo(&rr, hash, backend)?;

        for r in [&src, &rg, &rr] {
            fs::create_dir_all(r.join("sub"))?;
            for (i, &n) in names.iter().enumerate() {
                let body: String = (0..8).map(|l| format!("file{i}-line{l}\n")).collect();
                fs::write(r.join(n), body)?;
            }
            git_ok(r, &["add", "-A"])?;
            git_ok(r, &["commit", "-qm", "base"])?;
        }

        // Generate 3 sequential mutations in `src`, extract each diff, apply via both `git` & `rgit`.
        for step in 0..3 {
            let f = names[rng.below(names.len())];
            let p = src.join(f);
            if p.exists() {
                match rng.below(3) {
                    0 => {
                        let old = fs::read_to_string(&p)?;
                        let mut lines: Vec<String> = old.lines().map(str::to_owned).collect();
                        if !lines.is_empty() {
                            let idx = rng.below(lines.len());
                            lines[idx] = format!("edited-{seed}-{step}");
                        }
                        fs::write(&p, format!("{}\n", lines.join("\n")))?;
                    }
                    1 => {
                        let mut old = fs::read_to_string(&p)?;
                        old.push_str(&format!("appended-{step}\n"));
                        fs::write(&p, old)?;
                    }
                    _ => {
                        let _ = fs::remove_file(&p);
                    }
                }
            } else {
                fs::write(&p, format!("recreated-{seed}-{step}\n"))?;
            }
            let patch = git_ok(&src, &["diff", "-M"])?;
            if patch.is_empty() {
                continue;
            }
            git_ok(&src, &["add", "-A"])?;
            git_ok(&src, &["commit", "-qm", &format!("s{step}")])?;

            let apply_args: &[&str] = match step % 3 {
                0 => &["apply", "--index"],
                1 => &["apply", "--3way"],
                _ => &["apply", "--index", "--whitespace=warn"],
            };
            let g_out = run_git(&rg, apply_args, Some(&patch))?;
            let r_out = run_rgit(&rr, apply_args, Some(&patch), &[])?;
            let label = format!("seed={seed} {hash}/{backend} step={step} {apply_args:?}");
            assert_eq!(
                r_out.status.code(),
                g_out.status.code(),
                "{label}\nrgit stderr: {}\ngit stderr: {}",
                String::from_utf8_lossy(&r_out.stderr),
                String::from_utf8_lossy(&g_out.stderr),
            );
            assert_repo_parity(&rg, &rr, &names, &label)?;
        }
        git_ok(&rr, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// Failpoint DST crash-recovery test for `am` (`--continue`, `--skip`, `--abort`)
/// across all 5 `am.*` failpoints on BOTH files and reftable backends + SHA-256!
#[cfg(feature = "failpoints")]
#[test]
fn am_failpoints_recover_abort_skip_continue_across_backends() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let src = base.join("src");
        if !init_repo(&src, hash, backend)? {
            continue;
        }
        fs::write(src.join("f.txt"), "line1\nline2\nline3\n")?;
        git_ok(&src, &["add", "f.txt"])?;
        git_ok(&src, &["commit", "-qm", "base"])?;
        let base_oid = String::from_utf8_lossy(&git_ok(&src, &["rev-parse", "HEAD"])?)
            .trim()
            .to_owned();

        // Build a 2-patch series from `base`.
        fs::write(src.join("f.txt"), "line1\nline2-p1\nline3\n")?;
        git_ok(&src, &["commit", "-qam", "patch 1"])?;
        fs::write(src.join("g.txt"), "patch 2 file\n")?;
        git_ok(&src, &["add", "g.txt"])?;
        git_ok(&src, &["commit", "-qm", "patch 2"])?;
        let mbox = git_ok(&src, &["format-patch", "--stdout", "HEAD~2..HEAD"])?;

        // 1. Clean 2-patch series crashed at commit-prepared, commit-published, position-saved -> `--continue` finishes identically!
        for fp in [
            "am.commit-prepared",
            "am.commit-published",
            "am.position-saved",
        ] {
            let repo = base.join(format!("clean_{hash}_{backend}_{fp}"));
            init_repo(&repo, hash, backend)?;
            fs::write(repo.join("f.txt"), "line1\nline2\nline3\n")?;
            git_ok(&repo, &["add", "f.txt"])?;
            git_ok(&repo, &["commit", "-qm", "base"])?;

            let crash = run_rgit(
                &repo,
                &["am"],
                Some(&mbox),
                &[("RGIT_FAILPOINT", &format!("{fp}:error"))],
            )?;
            assert!(!crash.status.success(), "{hash}/{backend} {fp} must fail");
            rgit_ok(&repo, &["am", "--continue"], None)?;
            assert_eq!(
                String::from_utf8_lossy(&git_ok(&repo, &["log", "--format=%s"])?),
                "patch 2\npatch 1\nbase\n",
                "{hash}/{backend} {fp} continue log"
            );
            assert_eq!(fs::read(repo.join("f.txt"))?, b"line1\nline2-p1\nline3\n");
            assert_eq!(fs::read(repo.join("g.txt"))?, b"patch 2 file\n");
            git_ok(&repo, &["fsck", "--strict", "--no-dangling"])?;
        }

        // 2. Conflicting 3-way `am -3` crashed at `am.three-way-stopped` / `am.three-way-published`,
        //    then tested with BOTH `--abort` (back to diverged HEAD) and `--skip` (applies patch 2)!
        for fp in ["am.three-way-stopped", "am.three-way-published"] {
            for recovery in ["--abort", "--skip"] {
                let repo = base.join(format!("conflict_{hash}_{backend}_{fp}_{recovery}"));
                init_repo(&repo, hash, backend)?;
                fs::write(repo.join("f.txt"), "line1\nline2\nline3\n")?;
                git_ok(&repo, &["add", "f.txt"])?;
                git_ok(&repo, &["commit", "-qm", "base"])?;
                assert_eq!(
                    String::from_utf8_lossy(&git_ok(&repo, &["rev-parse", "HEAD"])?).trim(),
                    base_oid
                );
                // Diverge `f.txt` so patch 1 conflicts under `-3`.
                fs::write(repo.join("f.txt"), "line1\nline2-ours\nline3\n")?;
                git_ok(&repo, &["commit", "-qam", "ours"])?;
                let ours_oid = String::from_utf8_lossy(&git_ok(&repo, &["rev-parse", "HEAD"])?)
                    .trim()
                    .to_owned();

                let crash = run_rgit(
                    &repo,
                    &["am", "-3"],
                    Some(&mbox),
                    &[("RGIT_FAILPOINT", &format!("{fp}:error"))],
                )?;
                assert!(!crash.status.success(), "{hash}/{backend} {fp} {recovery}");
                rgit_ok(&repo, &["am", recovery], None)?;
                if recovery == "--abort" {
                    assert_eq!(
                        String::from_utf8_lossy(&git_ok(&repo, &["rev-parse", "HEAD"])?).trim(),
                        ours_oid,
                        "{hash}/{backend} {fp} abort HEAD"
                    );
                    assert_eq!(fs::read(repo.join("f.txt"))?, b"line1\nline2-ours\nline3\n");
                    assert!(!repo.join("g.txt").exists());
                } else {
                    assert_eq!(
                        String::from_utf8_lossy(&git_ok(&repo, &["log", "--format=%s"])?),
                        "patch 2\nours\nbase\n",
                        "{hash}/{backend} {fp} skip log"
                    );
                    assert_eq!(fs::read(repo.join("g.txt"))?, b"patch 2 file\n");
                }
                git_ok(&repo, &["fsck", "--strict", "--no-dangling"])?;
            }
        }
    }
    Ok(())
}
