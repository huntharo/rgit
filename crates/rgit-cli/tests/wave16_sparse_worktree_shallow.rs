//! Wave 16 Lane 3 CLI parity tests (PWR-1187, PWR-1189, PWR-1190, PWR-1191,
//! PWR-1193, PWR-1195, PWR-1174):
//! End-to-end differential tests against C Git for:
//! - W16-A: `clone --no-checkout` + `sparse-checkout set` + `checkout HEAD` / `checkout main`
//!   (both non-cone and cone + `--sparse-index` + `blame` + `status --porcelain=v2`).
//! - W16-C: `sparse-checkout set --no-cone --stdin` with 300 mixed patterns.
//! - W16-E: `add <outside-cone>` returns exit code 1 (matching C Git), `add --sparse` exits 0.
//! - W16-F: `mv`, `cherry-pick`, and `restore` with `--sparse-index`.
//! - W16-H: `rebase` inside a shallow repository.
//! - W16-L: `stash pop -q`, `stash apply -q`, `stash drop -q`.
//! - PWR-1174: `checkout --progress --force -B <branch>` and `--no-progress`.

use crate::support::{Result, git, git_command, rgit, rgit_subprocess, same};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| "non-utf8 path".into())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn w16_a_cli_no_checkout_sparse_checkout_non_cone_and_cone_sparse_index_blame() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-qb", "main"])?;
    fs::write(origin.join("README.md"), b"top\n")?;
    fs::create_dir_all(origin.join("kernel/sched"))?;
    fs::create_dir_all(origin.join("drivers/gpu"))?;
    fs::write(
        origin.join("kernel/sched/core.c"),
        b"int sched_init(void) {\n    return 0;\n}\n",
    )?;
    fs::write(
        origin.join("drivers/gpu/drm.c"),
        b"int drm(void) { return 0; }\n",
    )?;
    commit(&origin, "initial")?;

    // Repro 1: non-cone after clone --no-checkout
    let r1_rgit = temp.path().join("r1_rgit");
    let r1_git = temp.path().join("r1_git");
    let url = format!("file://{}", origin.display());
    for (dir, use_rgit) in [(&r1_rgit, true), (&r1_git, false)] {
        git(
            temp.path(),
            &["clone", "-q", "--no-checkout", &url, path_str(dir)?],
        )?;
        let patterns = b"/README.md\n/kernel/sched/*\n";
        if use_rgit {
            let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(dir)
                .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .as_mut()
                .ok_or("missing stdin")?
                .write_all(patterns)?;
            let out = child.wait_with_output()?;
            assert!(out.status.success(), "{out:?}");
            let out = rgit(dir, &["checkout", "main"])?;
            assert!(out.status.success(), "{out:?}");
        } else {
            let mut child = git_command(dir)
                .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .as_mut()
                .ok_or("missing stdin")?
                .write_all(patterns)?;
            let out = child.wait_with_output()?;
            assert!(out.status.success(), "{out:?}");
            git(dir, &["checkout", "-q", "main"])?;
        }
    }
    assert_eq!(
        git(&r1_rgit, &["ls-files", "-v"])?.stdout,
        git(&r1_git, &["ls-files", "-v"])?.stdout
    );
    assert!(r1_rgit.join("kernel/sched/core.c").exists());
    assert!(!r1_rgit.join("drivers").exists());
    same(&r1_rgit, &["status", "--porcelain=v2"])?;

    // Repro 2: cone + --sparse-index + --filter=blob:none --depth=1 --no-checkout + checkout HEAD + blame
    let r2 = temp.path().join("r2_cone");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--depth=1",
            "--no-checkout",
            &url,
            path_str(&r2)?,
        ],
    )?;
    assert!(
        rgit(
            &r2,
            &["sparse-checkout", "init", "--cone", "--sparse-index"]
        )?
        .status
        .success()
    );
    assert!(
        rgit(&r2, &["sparse-checkout", "set", "kernel/sched"])?
            .status
            .success()
    );
    let co = rgit(&r2, &["checkout", "HEAD"])?;
    assert!(co.status.success(), "checkout HEAD failed: {co:?}");
    assert!(r2.join("README.md").exists());
    assert!(r2.join("kernel/sched/core.c").exists());
    assert!(!r2.join("drivers").exists());
    let st = rgit(&r2, &["status", "--porcelain=v2"])?;
    assert!(st.status.success());
    assert!(
        st.stdout.is_empty(),
        "expected empty status, got: {}",
        String::from_utf8_lossy(&st.stdout)
    );
    let blame = rgit(&r2, &["blame", "kernel/sched/core.c"])?;
    assert!(
        blame.status.success(),
        "blame failed after sparse checkout HEAD: {blame:?}"
    );
    assert!(String::from_utf8_lossy(&blame.stdout).contains("sched_init"));
    let ls = String::from_utf8(git(&r2, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(
        ls.contains("S drivers/"),
        "expected sparse dir entry:\n{ls}"
    );
    Ok(())
}

#[test]
fn w16_c_cli_non_cone_300_patterns_parity() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-qb", "main"])?;
    fs::write(origin.join("top.md"), b"top\n")?;
    for d in 0..40 {
        let dir = origin.join(format!("dir{d:03}"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("keep.rs"), format!("// {d}\n"))?;
        fs::write(dir.join("drop.log"), format!("log {d}\n"))?;
    }
    commit(&origin, "init")?;

    let mut patterns = String::from("/top.md\n");
    for d in 0..150 {
        patterns.push_str(&format!("/dir{d:03}/*.rs\n"));
    }
    for d in 150..299 {
        patterns.push_str(&format!("/extra{d:03}/**\n"));
    }

    let c_rgit = temp.path().join("rgit");
    let c_git = temp.path().join("git");
    git(
        temp.path(),
        &["clone", "-q", path_str(&origin)?, path_str(&c_rgit)?],
    )?;
    git(
        temp.path(),
        &["clone", "-q", path_str(&origin)?, path_str(&c_git)?],
    )?;

    let mut rchild = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(&c_rgit)
        .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", c_rgit.join("no-global-config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    rchild
        .stdin
        .as_mut()
        .ok_or("missing stdin")?
        .write_all(patterns.as_bytes())?;
    let rout = rchild.wait_with_output()?;
    assert!(
        rout.status.success(),
        "rgit non-cone 300 patterns failed: {rout:?}"
    );

    let mut gchild = git_command(&c_git)
        .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    gchild
        .stdin
        .as_mut()
        .ok_or("missing stdin")?
        .write_all(patterns.as_bytes())?;
    let gout = gchild.wait_with_output()?;
    assert!(gout.status.success(), "git failed: {gout:?}");

    assert_eq!(
        git(&c_rgit, &["ls-files", "-v"])?.stdout,
        git(&c_git, &["ls-files", "-v"])?.stdout
    );
    Ok(())
}

#[test]
fn w16_e_cli_add_outside_cone_exit_code_1_and_add_sparse() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("in"))?;
    fs::create_dir_all(root.join("out"))?;
    fs::write(root.join("in/a.txt"), b"in\n")?;
    fs::write(root.join("out/b.txt"), b"out-1\n")?;
    commit(root, "base")?;

    assert!(
        rgit(
            root,
            &["sparse-checkout", "init", "--cone", "--sparse-index"]
        )?
        .status
        .success()
    );
    assert!(
        rgit(root, &["sparse-checkout", "set", "in"])?
            .status
            .success()
    );

    fs::create_dir_all(root.join("out"))?;
    fs::write(root.join("out/b.txt"), b"out-2\n")?;

    let cgit_res = git_command(root).args(["add", "out/b.txt"]).output()?;
    let rgit_res = rgit(root, &["add", "out/b.txt"])?;
    assert_eq!(cgit_res.status.code(), Some(1));
    assert_eq!(
        rgit_res.status.code(),
        Some(1),
        "rgit add outside sparse cone must exit 1 like C Git: {rgit_res:?}"
    );
    assert!(
        String::from_utf8_lossy(&rgit_res.stderr).contains("--sparse"),
        "expected --sparse hint in stderr: {}",
        String::from_utf8_lossy(&rgit_res.stderr)
    );

    let sparse_add = rgit(root, &["add", "--sparse", "out/b.txt"])?;
    assert!(sparse_add.status.success(), "{sparse_add:?}");
    let diff = String::from_utf8(git(root, &["diff", "--cached", "--name-only"])?.stdout)?;
    assert_eq!(diff.trim(), "out/b.txt");
    Ok(())
}

#[test]
fn w16_f_cli_mv_cherry_pick_restore_with_sparse_index() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::create_dir_all(root.join("a"))?;
    fs::create_dir_all(root.join("b"))?;
    fs::write(root.join("a/one.txt"), b"one\n")?;
    fs::write(root.join("b/outside.txt"), b"outside\n")?;
    commit(root, "base")?;

    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("a/picked.txt"), b"picked\n")?;
    commit(root, "topic")?;
    let topic_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_string();

    git(root, &["checkout", "-q", "main"])?;
    assert!(
        rgit(
            root,
            &["sparse-checkout", "init", "--cone", "--sparse-index"]
        )?
        .status
        .success()
    );
    assert!(
        rgit(root, &["sparse-checkout", "set", "a"])?
            .status
            .success()
    );

    let mv_out = rgit(root, &["mv", "a/one.txt", "a/two.txt"])?;
    assert!(mv_out.status.success(), "mv failed: {mv_out:?}");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(ls.contains("S b/"), "mv dropped sparse dir:\n{ls}");

    let rst_staged = rgit(root, &["restore", "--staged", "a/one.txt", "a/two.txt"])?;
    assert!(
        rst_staged.status.success(),
        "restore --staged failed: {rst_staged:?}"
    );
    fs::remove_file(root.join("a/two.txt"))?;
    let rst_wt = rgit(root, &["restore", "a/one.txt"])?;
    assert!(
        rst_wt.status.success(),
        "restore worktree failed: {rst_wt:?}"
    );
    assert_eq!(fs::read(root.join("a/one.txt"))?, b"one\n");

    let cp = rgit(root, &["cherry-pick", &topic_oid])?;
    assert!(cp.status.success(), "cherry-pick failed: {cp:?}");
    assert_eq!(fs::read(root.join("a/picked.txt"))?, b"picked\n");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(ls.contains("S b/"), "cherry-pick dropped sparse dir:\n{ls}");
    Ok(())
}

#[test]
fn w16_h_cli_shallow_rebase_parity() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-qb", "main"])?;
    for i in 1..=6 {
        fs::write(origin.join("main.txt"), format!("v{i}\n"))?;
        commit(&origin, &format!("c{i}"))?;
    }
    let url = format!("file://{}", origin.display());
    let rgit_repo = temp.path().join("shallow_rgit");
    let cgit_repo = temp.path().join("shallow_git");
    for dir in [&rgit_repo, &cgit_repo] {
        git(
            temp.path(),
            &["clone", "-q", "--depth=4", &url, path_str(dir)?],
        )?;
        git(dir, &["config", "user.name", "Test"])?;
        git(dir, &["config", "user.email", "test@example.invalid"])?;
        git(dir, &["checkout", "-qb", "topic", "HEAD~1"])?;
        fs::write(dir.join("topic.txt"), b"topic\n")?;
        commit(dir, "topic")?;
    }

    let r_out = rgit(&rgit_repo, &["rebase", "main"])?;
    assert!(r_out.status.success(), "shallow rebase failed: {r_out:?}");
    git(&cgit_repo, &["rebase", "-q", "main"])?;

    assert_eq!(
        git(&rgit_repo, &["rev-parse", "HEAD^{tree}"])?.stdout,
        git(&cgit_repo, &["rev-parse", "HEAD^{tree}"])?.stdout
    );
    assert_eq!(
        git(&rgit_repo, &["log", "--format=%s"])?.stdout,
        git(&cgit_repo, &["log", "--format=%s"])?.stdout
    );
    Ok(())
}

#[test]
fn w16_l_cli_stash_pop_apply_drop_quiet() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::write(root.join("f.txt"), b"base\n")?;
    commit(root, "base")?;

    for flag in ["-q", "--quiet"] {
        fs::write(root.join("f.txt"), b"wip\n")?;
        assert!(rgit(root, &["stash", "push", "-q"])?.status.success());
        let apply = rgit(root, &["stash", "apply", flag])?;
        assert!(apply.status.success(), "stash apply {flag}: {apply:?}");
        assert!(
            apply.stdout.is_empty() && apply.stderr.is_empty(),
            "{apply:?}"
        );
        let drop_out = rgit(root, &["stash", "drop", flag])?;
        assert!(drop_out.status.success(), "stash drop {flag}: {drop_out:?}");
        assert!(
            drop_out.stdout.is_empty() && drop_out.stderr.is_empty(),
            "{drop_out:?}"
        );

        assert!(rgit(root, &["stash", "push", "-q"])?.status.success());
        let pop = rgit(root, &["stash", "pop", flag])?;
        assert!(pop.status.success(), "stash pop {flag}: {pop:?}");
        assert!(pop.stdout.is_empty() && pop.stderr.is_empty(), "{pop:?}");
        assert_eq!(fs::read(root.join("f.txt"))?, b"wip\n");
    }
    Ok(())
}

#[test]
fn pwr1174_cli_checkout_progress_and_no_progress() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("a.txt"), b"v1\n")?;
    commit(root, "v1")?;

    let out = rgit_subprocess(
        root,
        &[
            "checkout",
            "--progress",
            "--force",
            "-B",
            "ci-branch",
            "HEAD",
        ],
    )?;
    assert!(out.status.success(), "checkout --progress failed: {out:?}");
    let head = String::from_utf8(git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout)?;
    assert_eq!(head.trim(), "ci-branch");

    let out = rgit_subprocess(root, &["checkout", "--no-progress", "main"])?;
    assert!(
        out.status.success(),
        "checkout --no-progress failed: {out:?}"
    );
    let head = String::from_utf8(git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout)?;
    assert_eq!(head.trim(), "main");
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn checkout_recovery_matches_physical_bytes_and_mode() -> Result {
    use crate::checkout_index_refs_geometric::native;
    use std::os::unix::fs::PermissionsExt;

    for hash in ["sha1", "sha256"] {
        for crlf in [true, false] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;
            git(root, &["config", "core.filemode", "false"])?;
            let file = root.join("file");
            if crlf {
                fs::write(root.join(".gitattributes"), b"file text eol=crlf\n")?;
            }
            fs::write(&file, b"base\n")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "side"])?;
            fs::write(&file, b"side\n")?;
            commit(root, "side")?;
            git(root, &["checkout", "-q", "main"])?;
            if !crlf {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
            }
            let before = fs::read(&file)?;
            assert_eq!(before, if crlf { &b"base\r\n"[..] } else { b"base\n" });
            let interrupted = native(root)
                .args(["checkout", "side"])
                .env("RGIT_FAILPOINT", "checkout.journal-published:error")
                .output()?;
            assert_eq!(interrupted.status.code(), Some(128), "{interrupted:?}");
            let journal = root.join(".git/checkout-projection.rgit");
            assert!(journal.exists());
            assert_eq!(fs::read(&file)?, before);

            let retry = native(root).args(["checkout", "side"]).output()?;
            assert!(retry.status.success(), "{hash} crlf={crlf}: {retry:?}");
            assert!(!journal.exists());
            assert_eq!(
                fs::read(file)?,
                if crlf { &b"side\r\n"[..] } else { b"side\n" }
            );
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
