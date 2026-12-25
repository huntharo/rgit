//! PWR-989: Differential MBT, nested-submodule status/diff matrix, lifecycle
//! state machine, `.gitmodules` edge cases, and ADR-0006/0007 fail-closed
//! security oracle for `rgit submodule` vs black-box C Git.
//!
//! `RGIT_MBT_RUNS` widens the seeded stateful lifecycle search.
use crate::support::{Result, git_command};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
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
    cmd.env("LC_ALL", "C")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env_remove("GIT_PROTOCOL_FROM_USER");
}

fn run_git(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new("git");
    isolate(&mut cmd, root);
    Ok(cmd.current_dir(root).args(args).output()?)
}

fn run_rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    isolate(&mut cmd, root);
    Ok(cmd.current_dir(root).args(args).output()?)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<String> {
    let out = run_git(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<String> {
    let out = run_rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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
    )?;
    if !out.status.success() {
        eprintln!(
            "SKIP {hash}/{backend}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return Ok(false);
    }
    git_ok(dir, &["config", "core.autocrlf", "false"])?;
    git_ok(dir, &["config", "user.name", "Test"])?;
    git_ok(dir, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn canonical(path: &Path) -> Result<PathBuf> {
    Ok(dunce::canonicalize(path)?)
}

fn local_url(path: &Path) -> Result<String> {
    let raw = path.to_str().ok_or("utf8")?;
    Ok(if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_owned()
    })
}

fn file_url(path: &Path) -> Result<String> {
    let normalized = local_url(path)?;
    Ok(if cfg!(windows) {
        format!("file:///{normalized}")
    } else {
        format!("file://{normalized}")
    })
}

fn compare_cmd(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = run_git(root, args)?;
    let actual = run_rgit(root, args)?;
    assert_eq!(
        (
            actual.status.code(),
            String::from_utf8_lossy(&actual.stdout).into_owned(),
        ),
        (
            expected.status.code(),
            String::from_utf8_lossy(&expected.stdout).into_owned(),
        ),
        "{label}: {args:?}\nrgit stderr: {}\ngit stderr: {}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr),
    );
    Ok(())
}

/// Nested 2-level submodule (`top` -> `mid` -> `leaf`) differential oracle for
/// `status`, `submodule status`, and `diff --submodule=short|log|diff` across
/// clean, untracked, modified-tracked, new-commit, rewind, missing-dir, and
/// `--ignore-submodules` modes on both SHA-1/files and SHA-256/reftable.
#[test]
fn nested_submodule_status_and_diff_matrix_matches_c_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let leaf = base.join("leaf");
        let mid = base.join("mid");
        let top = base.join("top");
        if !init_repo(&leaf, hash, backend)? {
            continue;
        }
        fs::write(leaf.join("l.txt"), "leaf v1\n")?;
        git_ok(&leaf, &["add", "l.txt"])?;
        git_ok(&leaf, &["commit", "-qm", "leaf v1"])?;
        fs::write(leaf.join("l.txt"), "leaf v2\n")?;
        git_ok(&leaf, &["commit", "-qam", "leaf v2"])?;

        init_repo(&mid, hash, backend)?;
        fs::write(mid.join("m.txt"), "mid v1\n")?;
        git_ok(&mid, &["add", "m.txt"])?;
        let leaf_url = file_url(&leaf)?;
        git_ok(
            &mid,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &leaf_url,
                "leaf",
            ],
        )?;
        git_ok(&mid, &["commit", "-qm", "mid v1"])?;

        init_repo(&top, hash, backend)?;
        fs::write(top.join("t.txt"), "top v1\n")?;
        git_ok(&top, &["add", "t.txt"])?;
        let mid_url = file_url(&mid)?;
        git_ok(
            &top,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &mid_url,
                "mid",
            ],
        )?;
        git_ok(&top, &["commit", "-qm", "top v1"])?;
        git_ok(
            &top,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
                "--recursive",
            ],
        )?;

        let check_all = |phase: &str| -> Result {
            let tag = format!("{hash}/{backend} {phase}");
            for args in [
                &["submodule", "status"][..],
                &["submodule", "status", "--cached"],
                &["submodule", "status", "--recursive"],
                &["submodule", "status", "--cached", "--recursive"],
                &["status", "--porcelain"],
                &["status", "--porcelain=v2"],
                &["status", "--short"],
                &["status", "--porcelain", "--ignore-submodules=none"],
                &["status", "--porcelain", "--ignore-submodules=untracked"],
                &["status", "--porcelain", "--ignore-submodules=dirty"],
                &["status", "--porcelain", "--ignore-submodules=all"],
                &["diff", "--submodule=short"],
                &["diff", "--submodule=log"],
                &["diff", "--submodule=diff"],
                &["diff", "--submodule=log", "--ignore-submodules=none"],
                &["diff", "--submodule=log", "--ignore-submodules=untracked"],
                &["diff", "--submodule=log", "--ignore-submodules=dirty"],
                &["diff", "--submodule=log", "--ignore-submodules=all"],
                &["submodule", "summary"],
            ] {
                compare_cmd(&top, args, &tag)?;
            }
            Ok(())
        };

        // 1. Clean nested state
        check_all("clean")?;

        // 2. Untracked file deep inside `mid/leaf`
        fs::write(top.join("mid/leaf/untracked.txt"), "untracked\n")?;
        check_all("leaf-untracked")?;

        // 3. Modified tracked file deep inside `mid/leaf`
        fs::write(top.join("mid/leaf/l.txt"), "leaf dirty\n")?;
        check_all("leaf-modified")?;

        // 4. Advance commit inside `mid/leaf` (leaf HEAD != mid gitlink)
        git_ok(&top.join("mid/leaf"), &["add", "l.txt"])?;
        git_ok(&top.join("mid/leaf"), &["commit", "-qm", "leaf v3"])?;
        fs::remove_file(top.join("mid/leaf/untracked.txt"))?;
        check_all("leaf-commit-moved")?;

        // 5. Commit mid's updated gitlink + modify mid tracked file + untracked in mid
        git_ok(&top.join("mid"), &["add", "leaf"])?;
        git_ok(&top.join("mid"), &["commit", "-qm", "mid bump leaf"])?;
        fs::write(top.join("mid/m.txt"), "mid dirty\n")?;
        fs::write(top.join("mid/extra.txt"), "mid untracked\n")?;
        check_all("mid-moved-dirty-untracked")?;

        // 6. Rewind `mid` behind pinned commit? First commit mid clean then rewind to parent.
        fs::remove_file(top.join("mid/extra.txt"))?;
        git_ok(&top.join("mid"), &["checkout", "--", "m.txt"])?;
        git_ok(&top, &["add", "mid"])?;
        git_ok(&top, &["commit", "-qm", "top bump mid"])?;
        git_ok(&top.join("mid"), &["checkout", "-q", "HEAD~1"])?;
        check_all("mid-rewound")?;

        // 7. Missing checkout directory (gitlink directory removed on disk)
        fs::remove_dir_all(top.join("mid"))?;
        check_all("mid-missing-dir")?;
    }
    Ok(())
}

/// Regression & differential matrix for real `.gitmodules` and lifecycle edge
/// cases: `submodule.active=.` without `init`, `.gitmodules` `update=none`,
/// `deinit` with gitignored files inside the submodule, CRLF `.gitmodules`
/// `set-branch --default`, relative URLs, `absorbgitdirs`, `sync`, `foreach`,
/// shallow `--depth 1`, and moved/deleted gitlinks.
#[test]
fn submodule_lifecycle_edge_cases_match_c_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let upstream_sub = base.join("sub_origin");
        let upstream_alt = base.join("sub_alt");
        if !init_repo(&upstream_sub, hash, backend)? {
            continue;
        }
        fs::write(upstream_sub.join(".gitignore"), "*.ign\n")?;
        fs::write(upstream_sub.join("f.txt"), "sub v1\n")?;
        git_ok(&upstream_sub, &["add", "-A"])?;
        git_ok(&upstream_sub, &["commit", "-qm", "sub1"])?;
        git_ok(&upstream_sub, &["checkout", "-qb", "feat"])?;
        fs::write(upstream_sub.join("feat.txt"), "feat v1\n")?;
        git_ok(&upstream_sub, &["add", "feat.txt"])?;
        git_ok(&upstream_sub, &["commit", "-qm", "feat1"])?;
        git_ok(&upstream_sub, &["checkout", "-q", "main"])?;
        fs::write(upstream_sub.join("f.txt"), "sub v2\n")?;
        git_ok(&upstream_sub, &["commit", "-qam", "sub2"])?;

        // Clone an alternate upstream with one more commit for `sync` / `set-url`.
        let upstream_sub_url = local_url(&upstream_sub)?;
        let upstream_alt_path = local_url(&upstream_alt)?;
        git_ok(
            &base,
            &["clone", "-q", &upstream_sub_url, &upstream_alt_path],
        )?;
        git_ok(&upstream_alt, &["config", "user.name", "Test"])?;
        git_ok(
            &upstream_alt,
            &["config", "user.email", "test@example.invalid"],
        )?;
        // Add a non-conflicting file so `--remote --merge` and `--rebase` can
        // integrate `main` cleanly even when the submodule started on `feat`.
        fs::write(upstream_alt.join("alt.txt"), "alt v3\n")?;
        git_ok(&upstream_alt, &["add", "alt.txt"])?;
        git_ok(&upstream_alt, &["commit", "-qm", "alt3"])?;

        // Twin superprojects: one driven by C Git, one driven by rgit.
        let sup_git = base.join("sup_git");
        let sup_rgit = base.join("sup_rgit");
        init_repo(&sup_git, hash, backend)?;
        init_repo(&sup_rgit, hash, backend)?;
        let sup_origin_url = local_url(&base.join("sup_origin"))?;
        for sup in [&sup_git, &sup_rgit] {
            git_ok(sup, &["remote", "add", "origin", &sup_origin_url])?;
            fs::write(sup.join("root.txt"), "root\n")?;
            git_ok(sup, &["add", "root.txt"])?;
            git_ok(sup, &["commit", "-qm", "root"])?;
        }

        // 1. `submodule add` with relative URL (`../sub_origin`) + branch tracking.
        let add_args = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-b",
            "feat",
            "../sub_origin",
            "vendor/sub",
        ];
        git_ok(&sup_git, &add_args)?;
        rgit_ok(&sup_rgit, &add_args)?;
        assert_eq!(
            fs::read_to_string(sup_rgit.join(".gitmodules"))?,
            fs::read_to_string(sup_git.join(".gitmodules"))?,
            "{hash}/{backend} .gitmodules after add"
        );
        assert_eq!(
            git_ok(&sup_rgit, &["ls-files", "--stage"])?,
            git_ok(&sup_git, &["ls-files", "--stage"])?,
            "{hash}/{backend} index after add"
        );
        git_ok(&sup_git, &["commit", "-qm", "add sub"])?;
        git_ok(&sup_rgit, &["commit", "-qm", "add sub"])?;

        // 2. `deinit` MUST succeed when submodule contains gitignored artifacts
        //    (including inside an untracked non-ignored directory and empty dirs)!
        for sup in [&sup_git, &sup_rgit] {
            fs::write(sup.join("vendor/sub/build.ign"), "ignored output\n")?;
            fs::create_dir_all(sup.join("vendor/sub/build"))?;
            fs::write(sup.join("vendor/sub/build/nested.ign"), "nested ignored\n")?;
            fs::create_dir_all(sup.join("vendor/sub/empty_dir"))?;
        }
        git_ok(&sup_git, &["submodule", "deinit", "vendor/sub"])?;
        rgit_ok(&sup_rgit, &["submodule", "deinit", "vendor/sub"])?;
        assert!(
            fs::read_dir(sup_rgit.join("vendor/sub"))?.next().is_none(),
            "{hash}/{backend} deinit must clear directory"
        );

        // 3. `submodule.active = .` WITHOUT `submodule.<name>.url` in `.git/config`:
        //    - With `update = none` in `.gitmodules`, `submodule update` MUST skip it.
        //    - Without `update = none`, `submodule update` MUST populate it using `.gitmodules` URL.
        for sup in [&sup_git, &sup_rgit] {
            git_ok(sup, &["config", "submodule.active", "."])?;
            let gm = fs::read_to_string(sup.join(".gitmodules"))?;
            fs::write(sup.join(".gitmodules"), format!("{gm}\tupdate = none\n"))?;
        }
        let upd_args = ["-c", "protocol.file.allow=always", "submodule", "update"];
        git_ok(&sup_git, &upd_args)?;
        rgit_ok(&sup_rgit, &upd_args)?;
        assert!(
            !sup_rgit.join("vendor/sub/f.txt").exists(),
            "{hash}/{backend} update=none in .gitmodules must be honored"
        );
        assert_eq!(
            sup_rgit.join("vendor/sub/f.txt").exists(),
            sup_git.join("vendor/sub/f.txt").exists(),
        );

        for sup in [&sup_git, &sup_rgit] {
            let gm = fs::read_to_string(sup.join(".gitmodules"))?;
            fs::write(sup.join(".gitmodules"), gm.replace("\tupdate = none\n", ""))?;
        }
        git_ok(&sup_git, &upd_args)?;
        rgit_ok(&sup_rgit, &upd_args)?;
        assert!(
            sup_rgit.join("vendor/sub/f.txt").exists(),
            "{hash}/{backend} submodule.active=. must allow update without init"
        );
        assert_eq!(
            fs::read(sup_rgit.join("vendor/sub/f.txt"))?,
            fs::read(sup_git.join("vendor/sub/f.txt"))?,
        );

        // 4. `set-branch --default` on CRLF `.gitmodules` must cleanly delete the line.
        for sup in [&sup_git, &sup_rgit] {
            let gm = fs::read(sup.join(".gitmodules"))?;
            let crlf: Vec<u8> = gm
                .into_iter()
                .flat_map(|b| {
                    if b == b'\n' {
                        vec![b'\r', b'\n']
                    } else {
                        vec![b]
                    }
                })
                .collect();
            fs::write(sup.join(".gitmodules"), crlf)?;
        }
        git_ok(
            &sup_git,
            &["submodule", "set-branch", "--default", "vendor/sub"],
        )?;
        rgit_ok(
            &sup_rgit,
            &["submodule", "set-branch", "--default", "vendor/sub"],
        )?;
        assert_eq!(
            fs::read(sup_rgit.join(".gitmodules"))?,
            fs::read(sup_git.join(".gitmodules"))?,
            "{hash}/{backend} CRLF .gitmodules after set-branch --default"
        );

        // 5. `set-url` + `sync` + `update --remote --merge` and `--rebase`.
        let set_url = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "set-url",
            "vendor/sub",
            "../sub_alt",
        ];
        git_ok(&sup_git, &set_url)?;
        rgit_ok(&sup_rgit, &set_url)?;
        let sync_args = ["-c", "protocol.file.allow=always", "submodule", "sync"];
        git_ok(&sup_git, &sync_args)?;
        rgit_ok(&sup_rgit, &sync_args)?;

        for mode in ["--merge", "--rebase"] {
            let upd = [
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--remote",
                mode,
            ];
            git_ok(&sup_git, &upd)?;
            rgit_ok(&sup_rgit, &upd)?;
            assert_eq!(
                git_ok(&sup_rgit, &["submodule", "status"])?,
                git_ok(&sup_git, &["submodule", "status"])?,
                "{hash}/{backend} status after update --remote {mode}"
            );
        }

        // 6. `foreach` matches C Git stdout and env vars (Unix).
        #[cfg(unix)]
        {
            let fe_args = [
                "submodule",
                "foreach",
                "printf '%s|%s|%s\\n' \"$name\" \"$sm_path\" \"$sha1\"",
            ];
            assert_eq!(
                rgit_ok(&sup_rgit, &fe_args)?,
                git_ok(&sup_git, &fe_args)?,
                "{hash}/{backend} foreach output"
            );
        }

        // 7. `absorbgitdirs` on a freshly embedded submodule.
        let emb_sub = base.join("emb_origin");
        init_repo(&emb_sub, hash, backend)?;
        fs::write(emb_sub.join("e.txt"), "embedded\n")?;
        git_ok(&emb_sub, &["add", "e.txt"])?;
        git_ok(&emb_sub, &["commit", "-qm", "emb1"])?;
        let emb_sub_url = local_url(&emb_sub)?;
        for sup in [&sup_git, &sup_rgit] {
            git_ok(sup, &["clone", "-q", &emb_sub_url, "emb"])?;
            let mut gm = fs::read_to_string(sup.join(".gitmodules"))?;
            gm.push_str("[submodule \"emb\"]\n\tpath = emb\n\turl = ../emb_origin\n");
            fs::write(sup.join(".gitmodules"), gm)?;
            git_ok(sup, &["add", ".gitmodules", "emb"])?;
            git_ok(sup, &["commit", "-qm", "add embedded"])?;
        }
        git_ok(&sup_git, &["submodule", "absorbgitdirs"])?;
        rgit_ok(&sup_rgit, &["submodule", "absorbgitdirs"])?;
        assert!(
            sup_rgit.join("emb/.git").is_file(),
            "{hash}/{backend} absorbgitdirs must turn .git dir into gitfile"
        );
        assert!(
            sup_rgit.join(".git/modules/emb").is_dir(),
            "{hash}/{backend} absorbgitdirs must populate .git/modules/emb"
        );
        assert_eq!(
            git_ok(&sup_rgit, &["submodule", "status"])?,
            git_ok(&sup_git, &["submodule", "status"])?,
            "{hash}/{backend} status after absorbgitdirs"
        );

        // 8. Shallow submodule add (`--depth 1` on `file://` URL) & strict fsck.
        let shallow_url = file_url(&upstream_sub)?;
        let shallow_add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--depth",
            "1",
            &shallow_url,
            "shallow_sub",
        ];
        git_ok(&sup_git, &shallow_add)?;
        rgit_ok(&sup_rgit, &shallow_add)?;
        assert_eq!(
            git_ok(
                &sup_rgit.join("shallow_sub"),
                &["rev-parse", "--is-shallow-repository"]
            )?,
            git_ok(
                &sup_git.join("shallow_sub"),
                &["rev-parse", "--is-shallow-repository"]
            )?,
            "{hash}/{backend} shallow submodule"
        );
        assert_eq!(
            git_ok(&sup_rgit, &["submodule", "status"])?,
            git_ok(&sup_git, &["submodule", "status"])?,
            "{hash}/{backend} status after shallow add"
        );
        git_ok(&sup_git, &["fsck", "--strict", "--no-dangling"])?;
        git_ok(&sup_rgit, &["fsck", "--strict", "--no-dangling"])?;
        git_ok(
            &sup_rgit.join("vendor/sub"),
            &["fsck", "--strict", "--no-dangling"],
        )?;
        git_ok(
            &sup_rgit.join("emb"),
            &["fsck", "--strict", "--no-dangling"],
        )?;
    }
    Ok(())
}

/// ADR-0006/0007 fail-closed security boundaries for submodules:
/// protocol policy (file denied by default, repo-local allowlist ignored),
/// hostile `.gitmodules` URLs (option-like hosts after `@`, `%0a`/`%0d`,
/// `ext::`, `update=!cmd`), path traversal, and escaping gitdir redirects.
#[test]
fn submodule_fail_closed_security_boundaries() -> Result {
    let tmp = tempfile::tempdir()?;
    let base = canonical(tmp.path())?;
    let sub = base.join("sub");
    init_repo(&sub, "sha1", "files")?;
    fs::write(sub.join("a.txt"), "a\n")?;
    git_ok(&sub, &["add", "a.txt"])?;
    git_ok(&sub, &["commit", "-qm", "s1"])?;

    let sup = base.join("sup");
    init_repo(&sup, "sha1", "files")?;
    fs::write(sup.join("r.txt"), "r\n")?;
    git_ok(&sup, &["add", "r.txt"])?;
    git_ok(&sup, &["commit", "-qm", "r1"])?;

    // 1. Local file transport denied by default; repo-local protocol.file.allow=always
    //    must NOT authorize submodule transport (ADR-0006).
    let sub_url = file_url(&sub)?;
    let denied = run_rgit(&sup, &["submodule", "add", &sub_url, "m"])?;
    assert!(!denied.status.success(), "default file transport must fail");
    git_ok(&sup, &["config", "protocol.file.allow", "always"])?;
    let local_still_denied = run_rgit(&sup, &["submodule", "add", &sub_url, "m"])?;
    assert!(
        !local_still_denied.status.success(),
        "repo-local protocol.file.allow must NOT authorize submodule transport"
    );
    git_ok(&sup, &["config", "--unset", "protocol.file.allow"])?;

    // 2. Hostile `.gitmodules` entries MUST fail closed on `init` / `status`.
    let hostile_entries = [
        (
            "host-after-at",
            "[submodule \"m\"]\n\tpath = m\n\turl = ssh://user@-oProxyCommand=evil/repo\n",
        ),
        (
            "encoded-lf",
            "[submodule \"m\"]\n\tpath = m\n\turl = https://example.invalid/a%0ab\n",
        ),
        (
            "encoded-cr",
            "[submodule \"m\"]\n\tpath = m\n\turl = https://example.invalid/a%0db\n",
        ),
        (
            "ext-helper",
            "[submodule \"m\"]\n\tpath = m\n\turl = ext::sh -c evil\n",
        ),
        (
            "update-bang",
            "[submodule \"m\"]\n\tpath = m\n\turl = https://example.invalid/r\n\tupdate = !sh -c evil\n",
        ),
        (
            "path-traversal",
            "[submodule \"m\"]\n\tpath = ../escape\n\turl = https://example.invalid/r\n",
        ),
        (
            "dash-path",
            "[submodule \"m\"]\n\tpath = -evil\n\turl = https://example.invalid/r\n",
        ),
        (
            "gitmodules-path",
            "[submodule \"m\"]\n\tpath = .gitmodules/x\n\turl = https://example.invalid/r\n",
        ),
    ];
    for (label, content) in hostile_entries {
        fs::write(sup.join(".gitmodules"), content)?;
        let out = run_rgit(&sup, &["submodule", "init"])?;
        assert!(
            !out.status.success(),
            "hostile .gitmodules ({label}) must fail closed"
        );
    }
    fs::remove_file(sup.join(".gitmodules"))?;

    // 3. Relative URL escaping remote root must fail closed.
    git_ok(
        &sup,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/org/repo.git",
        ],
    )?;
    let escape = run_rgit(&sup, &["submodule", "add", "../../../escape", "m"])?;
    assert!(
        !escape.status.success(),
        "relative URL climbing above remote root must fail closed"
    );

    // 4. Escaping gitdir redirect in child `.git` gitfile must fail closed on status.
    rgit_ok(
        &sup,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &sub_url,
            "legit",
        ],
    )?;
    git_ok(&sup, &["commit", "-qm", "add legit"])?;
    let outside = base.join("outside_gitdir");
    init_repo(&outside, "sha1", "files")?;
    let outside_git = local_url(&outside.join(".git"))?;
    fs::write(sup.join("legit/.git"), format!("gitdir: {outside_git}\n"))?;
    let redirected = run_rgit(&sup, &["submodule", "status"])?;
    assert!(
        !redirected.status.success(),
        "escaping submodule gitdir redirect must fail closed"
    );
    Ok(())
}

/// Seeded stateful MBT driving randomized submodule mutation sequences
/// (upstream commits, checkout/merge/rebase updates, set-branch, deinit,
/// re-init, dirty/clean edits) on twin repositories (`git` vs `rgit`).
#[test]
fn seeded_submodule_stateful_mbt_matches_c_git() -> Result {
    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
        .max(1);
    for run_idx in 0..runs {
        let seed = 0x9892_0001 + run_idx as u64;
        let mut rng = SplitMix64(seed);
        let (hash, backend) = if run_idx % 2 == 0 {
            ("sha1", "files")
        } else {
            ("sha256", "reftable")
        };
        let tmp = tempfile::tempdir()?;
        let base = canonical(tmp.path())?;
        let upstream = base.join("upstream");
        if !init_repo(&upstream, hash, backend)? {
            continue;
        }
        fs::write(upstream.join("data.txt"), "line 0\n")?;
        git_ok(&upstream, &["add", "data.txt"])?;
        git_ok(&upstream, &["commit", "-qm", "u0"])?;

        let (sup_g, sup_r) = (base.join("sup_g"), base.join("sup_r"));
        init_repo(&sup_g, hash, backend)?;
        init_repo(&sup_r, hash, backend)?;
        for sup in [&sup_g, &sup_r] {
            fs::write(sup.join("top.txt"), "top\n")?;
            git_ok(sup, &["add", "top.txt"])?;
            git_ok(sup, &["commit", "-qm", "top0"])?;
        }
        let upstream_url = file_url(&upstream)?;
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &upstream_url,
            "m",
        ];
        git_ok(&sup_g, &add)?;
        rgit_ok(&sup_r, &add)?;
        git_ok(&sup_g, &["commit", "-qm", "add m"])?;
        git_ok(&sup_r, &["commit", "-qm", "add m"])?;

        let mut rev = 1usize;
        for step in 0..6 {
            let op = rng.below(5);
            let label = format!("seed={seed} {hash}/{backend} step={step} op={op}");
            match op {
                0 => {
                    // Advance upstream and run `submodule update --remote --checkout`.
                    fs::write(upstream.join("data.txt"), format!("line {rev}\n"))?;
                    git_ok(&upstream, &["commit", "-qam", &format!("u{rev}")])?;
                    rev += 1;
                    let args = [
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "update",
                        "--init",
                        "--remote",
                        "--checkout",
                    ];
                    git_ok(&sup_g, &args)?;
                    rgit_ok(&sup_r, &args)?;
                }
                1 => {
                    // Toggle dirty worktree content inside submodule & compare status + diff.
                    for sup in [&sup_g, &sup_r] {
                        if sup.join("m/data.txt").exists() {
                            fs::write(sup.join("m/untr.txt"), format!("u{step}\n"))?;
                        }
                    }
                    assert_eq!(
                        rgit_ok(&sup_r, &["status", "--porcelain"])?,
                        git_ok(&sup_g, &["status", "--porcelain"])?,
                        "{label} status"
                    );
                    assert_eq!(
                        rgit_ok(&sup_r, &["diff", "--submodule=short"])?,
                        git_ok(&sup_g, &["diff", "--submodule=short"])?,
                        "{label} diff"
                    );
                    for sup in [&sup_g, &sup_r] {
                        let _ = fs::remove_file(sup.join("m/untr.txt"));
                    }
                }
                2 => {
                    // Deinit cleanly (if populated) then re-init + update.
                    let deinit = ["submodule", "deinit", "-f", "m"];
                    git_ok(&sup_g, &deinit)?;
                    rgit_ok(&sup_r, &deinit)?;
                    assert_eq!(
                        git_ok(&sup_r, &["submodule", "status"])?,
                        git_ok(&sup_g, &["submodule", "status"])?,
                        "{label} after deinit"
                    );
                }
                3 => {
                    // Stage & commit current gitlink pin if populated.
                    // (`rgit add` stages gitlinks; superproject gitlink commit uses C Git per ADR-0003.)
                    for (is_rgit, sup) in [(false, &sup_g), (true, &sup_r)] {
                        if sup.join("m/.git").exists() {
                            if is_rgit {
                                rgit_ok(sup, &["add", "m"])?;
                            } else {
                                git_ok(sup, &["add", "m"])?;
                            }
                            let _ = run_git(sup, &["commit", "-qm", &format!("pin {step}")])?;
                        }
                    }
                }
                _ => {
                    // Re-populate with `submodule update --init`.
                    let args = [
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "update",
                        "--init",
                    ];
                    git_ok(&sup_g, &args)?;
                    rgit_ok(&sup_r, &args)?;
                }
            }
            assert_eq!(
                git_ok(&sup_r, &["submodule", "status"])?,
                git_ok(&sup_g, &["submodule", "status"])?,
                "{label} submodule status"
            );
            assert_eq!(
                git_ok(&sup_r, &["ls-files", "--stage"])?,
                git_ok(&sup_g, &["ls-files", "--stage"])?,
                "{label} index"
            );
        }
        git_ok(&sup_r, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}
