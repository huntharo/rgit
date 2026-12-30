//! Wave 17 Lane 4 (PWR-1202: W17-F2 & W17-F3) core unit/integration tests:
//! - W17-F2: `Repository::list_branches` linked-worktree path tracking and
//!   `ref_format` `%(worktreepath)` / `%(HEAD)` across primary, linked,
//!   detached, orphan, locked, prunable, and bare repositories (SHA-1/SHA-256,
//!   files/reftable).
//! - W17-F3: `LocalRepository::abbreviate_worktree_heads` dynamic auto-abbrev
//!   scaling, `core.abbrev` config/override parsing, and column-width padding.

use crate::common::{Result, git, git_command};
use rgit_core::ref_format::{Format, RefQuery, RefSource};
use rgit_core::write::LocalRepository;
use rgit_core::{BranchSelection, Repository};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| "non-utf8 path".into())
}

fn git_spelling(p: &Path) -> Result<String> {
    let text = path_str(p)?;
    #[cfg(windows)]
    {
        let path = text.strip_prefix(r"\\?\").unwrap_or(text);
        let path = path
            .strip_prefix(r"UNC\")
            .map_or_else(|| path.to_owned(), |p| format!("//{p}"));
        Ok(path.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    Ok(text.to_owned())
}

fn canonical(p: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(p)?)
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn w17_f2_list_branches_and_worktreepath_across_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let main = temp.path().join("main");
            fs::create_dir(&main)?;
            git(
                &main,
                &[
                    "init",
                    "-qb",
                    "main",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={refs}"),
                ],
            )?;
            fs::write(main.join("a.txt"), b"alpha\n")?;
            commit(&main, "initial")?;
            git(&main, &["branch", "feat/beta"])?;
            git(&main, &["branch", "feat/gamma"])?;
            git(&main, &["branch", "feat/prunable"])?;

            let wt_beta = temp.path().join("wt-beta");
            let wt_detached = temp.path().join("wt-detached");
            let wt_prunable = temp.path().join("wt-prunable");
            git(
                &main,
                &["worktree", "add", "-q", path_str(&wt_beta)?, "feat/beta"],
            )?;
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path_str(&wt_detached)?,
                    "HEAD",
                ],
            )?;
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    path_str(&wt_prunable)?,
                    "feat/prunable",
                ],
            )?;
            let wt_prunable_canon = canonical(&wt_prunable)?;
            fs::remove_dir_all(&wt_prunable)?;

            let main_canon = canonical(&main)?;
            let wt_beta_canon = canonical(&wt_beta)?;

            // From primary worktree: main is current (worktree=None), beta & prunable have paths.
            let main_repo = Repository::discover_history(&main)?;
            let rows = main_repo.list_branches(&BranchSelection {
                locals: true,
                verbose: true,
                ..BranchSelection::default()
            })?;
            let find = |name: &[u8]| rows.iter().find(|row| row.name == name);
            let main_row = find(b"main").ok_or("missing main row")?;
            assert!(main_row.current);
            assert!(main_row.worktree.is_none());

            let beta_row = find(b"feat/beta").ok_or("missing feat/beta row")?;
            assert!(!beta_row.current);
            assert_eq!(
                beta_row.worktree.as_deref().map(canonical).transpose()?,
                Some(wt_beta_canon.clone())
            );

            let gamma_row = find(b"feat/gamma").ok_or("missing feat/gamma row")?;
            assert!(!gamma_row.current);
            assert!(gamma_row.worktree.is_none());

            let prunable_row = find(b"feat/prunable").ok_or("missing feat/prunable row")?;
            assert!(!prunable_row.current);
            assert_eq!(
                prunable_row
                    .worktree
                    .as_deref()
                    .map(git_spelling)
                    .transpose()?,
                Some(git_spelling(&wt_prunable_canon)?)
            );

            // From linked worktree: feat/beta is current (worktree=None), main has main path.
            let beta_repo = Repository::discover_history(&wt_beta)?;
            let beta_rows = beta_repo.list_branches(&BranchSelection {
                locals: true,
                ..BranchSelection::default()
            })?;
            let b_beta = beta_rows
                .iter()
                .find(|row| row.name == b"feat/beta")
                .ok_or("missing feat/beta")?;
            assert!(b_beta.current);
            assert!(b_beta.worktree.is_none());
            let b_main = beta_rows
                .iter()
                .find(|row| row.name == b"main")
                .ok_or("missing main")?;
            assert!(!b_main.current);
            assert_eq!(
                b_main.worktree.as_deref().map(canonical).transpose()?,
                Some(main_canon.clone())
            );

            // From detached linked worktree: HEAD row is current, both main & beta have paths.
            let detached_repo = Repository::discover_history(&wt_detached)?;
            let detached_rows = detached_repo.list_branches(&BranchSelection {
                locals: true,
                ..BranchSelection::default()
            })?;
            assert!(
                detached_rows
                    .first()
                    .is_some_and(|row| row.current && row.worktree.is_none())
            );
            assert_eq!(
                detached_rows
                    .iter()
                    .find(|row| row.name == b"main")
                    .and_then(|row| row.worktree.as_deref())
                    .map(canonical)
                    .transpose()?,
                Some(main_canon.clone())
            );
            assert_eq!(
                detached_rows
                    .iter()
                    .find(|row| row.name == b"feat/beta")
                    .and_then(|row| row.worktree.as_deref())
                    .map(canonical)
                    .transpose()?,
                Some(wt_beta_canon.clone())
            );

            // ref_format %(HEAD) and %(worktreepath) from linked worktree.
            let format = Format::parse("%(HEAD)|%(refname:short)|%(worktreepath)")?;
            let formatted = beta_repo.ref_rows(&RefQuery {
                source: RefSource::Branches {
                    locals: true,
                    remotes: false,
                },
                patterns: &[],
                include_root: false,
                exclude: &[],
                start_after: None,
                quote: None,
                merged: &[],
                no_merged: &[],
                contains: &[],
                no_contains: &[],
                points_at: &[],
                ignore_case: false,
                sort: &[],
                count: None,
                format: &format,
                config_directory: Some(&wt_beta),
                config_overrides: &[],
            })?;
            let lines: Vec<String> = formatted
                .into_iter()
                .map(|row| String::from_utf8(row).map_err(Into::into))
                .collect::<Result<_>>()?;
            let beta_path = git_spelling(&wt_beta_canon)?;
            let main_path = git_spelling(&main_canon)?;
            assert!(
                lines
                    .iter()
                    .any(|line| line == &format!("*|feat/beta|{beta_path}")),
                "{lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line == &format!(" |main|{main_path}")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|line| line == " |feat/gamma|"),
                "{lines:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn w17_f2_bare_repo_worktreepath_and_linked_precedence() -> Result {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("src");
    fs::create_dir(&src)?;
    git(&src, &["init", "-qb", "main"])?;
    fs::write(src.join("f.txt"), b"hello\n")?;
    commit(&src, "c1")?;
    git(&src, &["branch", "topic"])?;

    let bare = temp.path().join("bare.git");
    git(
        temp.path(),
        &["clone", "-q", "--bare", path_str(&src)?, path_str(&bare)?],
    )?;
    let wt_topic = temp.path().join("wt-topic");
    git(
        &bare,
        &["worktree", "add", "-q", path_str(&wt_topic)?, "topic"],
    )?;
    let bare_canon = canonical(&bare)?;
    let wt_topic_canon = canonical(&wt_topic)?;

    // Inside bare repo: main is current, topic has wt_topic path.
    let bare_repo = Repository::discover_history(&bare)?;
    let rows = bare_repo.list_branches(&BranchSelection {
        locals: true,
        ..BranchSelection::default()
    })?;
    let topic = rows
        .iter()
        .find(|row| row.name == b"topic")
        .ok_or("missing topic")?;
    assert_eq!(
        topic.worktree.as_deref().map(canonical).transpose()?,
        Some(wt_topic_canon.clone())
    );

    // Inside wt_topic: topic is current, main points to bare.git.
    let wt_repo = Repository::discover_history(&wt_topic)?;
    let wt_rows = wt_repo.list_branches(&BranchSelection {
        locals: true,
        ..BranchSelection::default()
    })?;
    let main_row = wt_rows
        .iter()
        .find(|row| row.name == b"main")
        .ok_or("missing main")?;
    assert_eq!(
        main_row.worktree.as_deref().map(canonical).transpose()?,
        Some(bare_canon.clone())
    );

    // Once a non-bare linked worktree checks out `main`, it takes precedence over bare.git.
    let wt_main = temp.path().join("wt-main");
    git(
        &bare,
        &["worktree", "add", "-q", path_str(&wt_main)?, "main"],
    )?;
    let wt_main_canon = canonical(&wt_main)?;
    let wt_rows_after = wt_repo.list_branches(&BranchSelection {
        locals: true,
        ..BranchSelection::default()
    })?;
    let main_after = wt_rows_after
        .iter()
        .find(|row| row.name == b"main")
        .ok_or("missing main")?;
    assert_eq!(
        main_after.worktree.as_deref().map(canonical).transpose()?,
        Some(wt_main_canon)
    );
    Ok(())
}

#[test]
fn w17_f3_worktree_abbrev_config_and_dynamic_scaling() -> Result {
    // 1. Verify config overrides and SHA-1 vs SHA-256 width rules.
    for (hash, hex_len) in [("sha1", 40usize), ("sha256", 64usize)] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("repo");
        fs::create_dir(&root)?;
        git(
            &root,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::write(root.join("f"), b"content\n")?;
        commit(&root, "c1")?;
        let orphan = temp.path().join("wt-orphan");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--orphan",
                "-b",
                "orph",
                path_str(&orphan)?,
            ],
        )?;

        let local = LocalRepository::discover_tags(&root)?;
        let entries = local.worktrees()?;
        assert_eq!(entries.len(), 2);

        // Default auto-abbrev on small repo -> 7 chars for both commit and orphan null OID.
        let (ids, width) = local.abbreviate_worktree_heads(&entries)?;
        assert_eq!(width, 7);
        assert_eq!(ids[0].as_deref().map(str::len), Some(7));
        assert_eq!(ids[1].as_deref(), Some("0000000"));

        // Override core.abbrev=10.
        let ov_10 = [OsString::from("core.abbrev=10")];
        let (ids, width) = rgit_core::with_config_overrides(&ov_10, || {
            local.abbreviate_worktree_heads(&entries)
        })??;
        assert_eq!(width, 10);
        assert_eq!(ids[0].as_deref().map(str::len), Some(10));
        assert_eq!(ids[1].as_deref(), Some("0000000000"));

        // Override core.abbrev=no -> full hash, column width 64 (C Git GIT_MAX_HEXSZ).
        let ov_no = [OsString::from("core.abbrev=no")];
        let (ids, width) = rgit_core::with_config_overrides(&ov_no, || {
            local.abbreviate_worktree_heads(&entries)
        })??;
        assert_eq!(width, 64);
        assert_eq!(ids[0].as_deref().map(str::len), Some(hex_len));
        assert_eq!(ids[1].as_deref(), Some("0".repeat(hex_len).as_str()));

        // Invalid core.abbrev=3 must return an error.
        let ov_bad = [OsString::from("core.abbrev=3")];
        let bad = rgit_core::with_config_overrides(&ov_bad, || {
            local.abbreviate_worktree_heads(&entries)
        })?;
        assert!(bad.is_err(), "expected core.abbrev=3 to be rejected");
    }

    // 2. Verify dynamic auto-abbrev scales to 8 chars when packed objects > 16,384.
    let temp = tempfile::tempdir()?;
    let large = temp.path().join("large");
    fs::create_dir(&large)?;
    git(&large, &["init", "-qb", "main"])?;
    let mut child = git_command(&large)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    writeln!(stdin, "commit refs/heads/main")?;
    writeln!(stdin, "committer T <t@example.invalid> 1700000000 +0000")?;
    writeln!(stdin, "data 4\ninit")?;
    // 17,000 distinct blobs -> > 16,384 objects -> auto-abbrev = 8 hex digits.
    for i in 0..17_000u32 {
        let payload = format!("v{i}\n");
        writeln!(
            stdin,
            "M 100644 inline d{:02}/f{i:05}\ndata {}\n{payload}",
            i / 1000,
            payload.len()
        )?;
    }
    writeln!(stdin, "done")?;
    drop(stdin);
    assert!(child.wait()?.success());
    git(&large, &["checkout", "-q", "main"])?;
    git(&large, &["repack", "-adq"])?;

    let local = LocalRepository::discover_tags(&large)?;
    let entries = local.worktrees()?;
    let (ids, width) = local.abbreviate_worktree_heads(&entries)?;
    assert_eq!(
        width, 8,
        "expected 8-char auto-abbrev for >16k packed objects"
    );
    assert_eq!(ids[0].as_deref().map(str::len), Some(8));
    Ok(())
}
