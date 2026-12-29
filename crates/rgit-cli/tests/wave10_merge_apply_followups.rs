//! Reduced Wave 9 merges. Compare the entire tree ID and stage listing
//! with Git in both parent orders, including the exit code for clean union.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn branches(hash: &str, write: impl Fn(&Path, usize) -> Result) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    // The crash oracle compares every pre-existing lock. A detached Git
    // maintenance job could release objects/maintenance.lock between reads.
    git(root, &["config", "maintenance.auto", "false"])?;
    for (i, name) in ["main", "left", "right"].into_iter().enumerate() {
        if i != 0 {
            git(root, &["switch", "-qc", name, "main"])?;
        }
        write(root, i)?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", name])?;
    }
    Ok(dir)
}

fn compare(root: &Path, status: i32) -> Result {
    for [a, b] in [["left", "right"], ["right", "left"]] {
        let args = ["merge-tree", "--write-tree", "--no-messages", a, b];
        let expected = git_command(root).args(args).output()?;
        assert_eq!(expected.status.code(), Some(status));
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), Some(status), "{:?}", actual.stderr);
        assert_eq!(
            String::from_utf8(actual.stdout)?,
            String::from_utf8(expected.stdout)?
        );
    }
    Ok(())
}

#[test]
fn union_refinement_matches_each_conflict_style() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            fs::write(root.join(".gitattributes"), b"changes merge=union\n")?;
            let entry = ["", "first\n\n", "second\n\n"][i];
            fs::write(root.join("changes"), format!("title\n\n{entry}previous\n"))?;
            Ok(())
        })?;
        for style in ["merge", "diff3", "zdiff3"] {
            git(dir.path(), &["config", "merge.conflictStyle", style])?;
            compare(dir.path(), 0)?;
        }
    }
    Ok(())
}

#[test]
fn split_rename_follows_directory_move_before_staging() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            match i {
                0 => {
                    fs::create_dir_all(root.join("old/nested"))?;
                    fs::write(root.join("old/anchor"), b"anchor\n")?;
                    fs::write(root.join("old/file"), b"same directory\nsecond\nthird\n")?;
                    fs::write(root.join("old/nested/build"), b"nested\nscript\nlines\n")?;
                }
                1 => fs::rename(root.join("old"), root.join("new"))?,
                _ => {
                    // Redis renamed within a directory, dotnet also
                    // lifted a script from a child to its parent.
                    fs::rename(root.join("old/file"), root.join("old/renamed"))?;
                    fs::write(
                        root.join("old/renamed"),
                        b"same directory\nsecond\nchanged\n",
                    )?;
                    fs::rename(root.join("old/nested/build"), root.join("old/build"))?;
                }
            }
            Ok(())
        })?;
        #[cfg(debug_assertions)]
        {
            // Before Git materializes the expected tree, interrupt the
            // first new object. A retry must still produce the same stages.
            let root = dir.path();
            let index = fs::read(root.join(".git/index"))?;
            let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
            crate::lifecycle_support::crash::crash(
                root,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--no-messages",
                    "left",
                    "right",
                ],
                "object.before-publish",
            )?;
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, tip);
            assert_eq!(
                fs::read(root.join("old/build"))?,
                b"nested\nscript\nlines\n"
            );
            assert!(!root.join("new").exists());
        }
        for policy in ["conflict", "true", "false"] {
            git(dir.path(), &["config", "merge.directoryRenames", policy])?;
            compare(dir.path(), 1)?;
        }
    }
    Ok(())
}

#[test]
fn split_rename_collisions_preserve_stages_and_file_origin() -> Result {
    for hash in ["sha1", "sha256"] {
        for directory in [false, true] {
            let dir = branches(hash, |root, i| {
                match i {
                    0 => {
                        fs::create_dir(root.join("old"))?;
                        fs::write(root.join("old/anchor"), b"anchor\n")?;
                        for name in ["old/a", "old/z"]
                            .iter()
                            .take(if directory { 1 } else { 2 })
                        {
                            fs::write(root.join(name), b"one\ntwo\nthree\nfour\n")?;
                        }
                    }
                    1 => {
                        fs::rename(root.join("old"), root.join("new"))?;
                        if directory {
                            fs::create_dir(root.join("new/foo"))?;
                            fs::write(root.join("new/foo/test"), b"child\n")?;
                        } else {
                            fs::rename(root.join("new/a"), root.join("new/b"))?;
                            fs::write(root.join("new/z"), b"one\ntwo\nthree\nmodified\n")?;
                        }
                    }
                    _ if directory => fs::rename(root.join("old/a"), root.join("old/foo"))?,
                    _ => {
                        fs::rename(root.join("old/a"), root.join("old/aa"))?;
                        fs::rename(root.join("old/z"), root.join("old/b"))?;
                    }
                }
                Ok(())
            })?;
            let root = dir.path();
            compare(root, 1)?;
            let path = root.join(if directory { "new/foo~HEAD" } else { "new/b" });
            let args = ["merge", "left"];
            let actual = rgit(root, &args)?;
            assert_eq!(actual.status.code(), Some(1), "{:?}", actual.stderr);
            let stages = git(root, &["ls-files", "-u"])?.stdout;
            let bytes = fs::read(&path)?;
            git(root, &["merge", "--abort"])?;
            let expected = git_command(root).args(args).output()?;
            assert_eq!(expected.status.code(), Some(1));
            assert_eq!(stages, git(root, &["ls-files", "-u"])?.stdout);
            assert_eq!(bytes, fs::read(&path)?);
        }
    }
    Ok(())
}

#[cfg(any(debug_assertions, target_os = "macos"))]
fn forced_patch(root: &Path, hash: &str) -> Result<Vec<u8>> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::write(root.join(".gitattributes"), "mapped diff\n")?;
    fs::write(root.join("a"), "before\n")?;
    fs::write(root.join("mapped"), b"v\x001\x00\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("a"), "after\n")?;
    fs::write(root.join("mapped"), b"v\x002\x00\n")?;
    let patch = git(root, &["diff", "--full-index", "--binary"])?.stdout;
    assert!(patch.windows(4).any(|w| w == b"+v\x002"));
    fs::write(root.join(".git/input"), &patch)?;
    git(root, &["reset", "--hard", "-q"])?;
    Ok(patch)
}

#[cfg(debug_assertions)]
#[test]
fn unified_binary_preflight_and_crash_replay() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let patch = forced_patch(root, hash)?;
        let args = ["apply", "--index", ".git/input"];
        let index = fs::read(root.join(".git/index"))?;
        let objects = git(root, &["count-objects", "-v"])?.stdout;
        let mut invalid = patch.clone();
        let at = invalid
            .windows(4)
            .position(|w| w == b"+v\x002")
            .ok_or("postimage")?;
        invalid[at + 3] = b'3';
        fs::write(root.join(".git/input"), invalid)?;
        assert!(!rgit(root, &args)?.status.success());
        assert_eq!(git(root, &["count-objects", "-v"])?.stdout, objects);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("a"))?, b"before\n");
        assert_eq!(fs::read(root.join("mapped"))?, b"v\x001\x00\n");
        assert!(!root.join(".git/rgit-apply").exists());
        assert!(!root.join(".git/index.lock").exists());

        fs::write(root.join(".git/input"), patch)?;
        git(root, &args)?;
        let expected = git(root, &["write-tree"])?.stdout;
        for cut in [
            "apply.journal-published",
            "apply.worktree-published",
            "apply.index-published",
        ] {
            git(root, &["reset", "--hard", "-q"])?;
            crate::lifecycle_support::crash::crash(root, &args, cut)?;
            let (before, after) = (b"v\x001\x00\n", b"v\x002\x00\n");
            let work = cut != "apply.journal-published";
            let staged = cut == "apply.index-published";
            assert_eq!(
                fs::read(root.join("mapped"))?,
                if work { after } else { before }
            );
            assert_eq!(
                git(root, &["show", ":mapped"])?.stdout,
                if staged { after } else { before }
            );
            let out = rgit(root, &args)?;
            assert!(out.status.success(), "{cut} {out:?}");
            assert_eq!(git(root, &["write-tree"])?.stdout, expected);
            assert_eq!(fs::read(root.join("a"))?, b"after\n");
            assert_eq!(fs::read(root.join("mapped"))?, after);
            assert!(!root.join(".git/rgit-apply").exists());
            assert!(!root.join(".git/index.lock").exists());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_unified_binary_apply_preserves_mapped_edits() -> Result {
    use crate::lifecycle_write_gates::apfs;
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            forced_patch(root, hash)?;
            let index = fs::read(root.join(".git/index"))?;
            let command = vec![
                env!("CARGO_BIN_EXE_rgit").into(),
                "-C".into(),
                root.display().to_string(),
                "apply".into(),
                "--index".into(),
                ".git/input".into(),
            ];
            let evidence = apfs::map_and_run(root, phase, 1_700_000_000, &[command])?;
            if let Some(reason) = evidence.skipped {
                assert!(std::env::var_os("CI").is_none(), "{reason}");
                eprintln!("{reason}");
                continue;
            }
            assert_ne!(evidence.results[0].0, 0, "{:?}", evidence.results);
            assert_eq!(
                fs::read(root.join("mapped"))?,
                b"v\x001\x00\n".map(|b| b ^ 1)
            );
            assert_eq!(fs::read(root.join("a"))?, b"before\n");
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert!(!root.join(".git/rgit-apply").exists());
            eprintln!("PASS APFS {phase} {hash} {}", evidence.stat);
        }
    }
    Ok(())
}

#[test]
fn repeated_lines_do_not_swallow_remaining_histogram_matches() -> Result {
    // One byte per line. Node has a long chain of unbalanced anchors.
    // Redis has a high-frequency prefix that exhausts the scan budget
    // before a shorter region containing one shared Y on the left.
    let node = |unit: &str, tail: &str| unit.repeat(24) + tail;
    let redis = |first: &str| "XA".repeat(55) + "BC" + first + &"DY".repeat(9) + "EF";
    let examples = [
        (
            "depth",
            [
                node("AXXX", "XXAXX"),
                node("AYYY", "YYAYY"),
                node("AXXX", "ZXAXX"),
            ],
        ),
        (
            "scan",
            [redis("DY"), "WA".repeat(200) + "BCWWWWYWWWWEF", redis("ZY")],
        ),
    ];
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            for (name, sides) in &examples {
                let data: Vec<_> = sides[i].bytes().flat_map(|b| [b, b'\n']).collect();
                fs::write(root.join(name), data)?;
            }
            Ok(())
        })?;
        compare(dir.path(), 1)?;
    }
    Ok(())
}
