//! Reduced cases from the corpus audit. Git supplies the trees, stages,
//! patch bytes and expected reports independently of the Rust implementation.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", "--object-format", hash],
    )?;
    git(dir.path(), &["config", "core.autocrlf", "false"])?;
    git(dir.path(), &["config", "maintenance.auto", "false"])?;
    Ok(dir)
}
fn commit(root: &Path) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "fixture"])?;
    Ok(())
}
fn check_merge(root: &Path) -> Result {
    for pair in [["left", "right"], ["right", "left"]] {
        let args = [
            "merge-tree",
            "--write-tree",
            "--no-messages",
            pair[0],
            pair[1],
        ];
        let oracle = git_command(root).args(args).output()?;
        assert_eq!(oracle.status.code(), Some(1));
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), Some(1), "{:?}", actual.stderr);
        assert_eq!(
            String::from_utf8(actual.stdout)?,
            String::from_utf8(oracle.stdout)?
        );
    }
    Ok(())
}

#[test]
fn empty_base_crlf_repeated_lines_and_short_identical_edits() -> Result {
    // One symbol per line. These isolate histogram tie-breaking around
    // deletions in http.js and tls.js and the shared V8 edits between
    // two conflicts that should be rendered as one.
    // A shared line occurring 65 times is just beyond histogram's
    // occurrence cap. The fallback must still align the solitary match.
    let base = format!("{}X{}", "A".repeat(16), "A".repeat(49));
    let right = base.replace('X', "Y");
    let http = format!("ABCCCCDECFCGCHCIJCKACLACMCNOCPB{}QC", "C".repeat(51));
    let examples = [
        ("http", [http.as_str(), "CCCCCR", "C"]),
        ("tie", ["AAFFFAAFDFFF", "LFFAFF", "AARFFAAFDFFT"]),
        ("tls", [base.as_str(), "BCDEFGAL", right.as_str()]),
        ("near", ["ABXCY", "PBZCQ", "QBZCP"]),
    ];
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        for (i, branch) in ["main", "left", "right"].into_iter().enumerate() {
            if i > 0 {
                git(root, &["switch", "-qc", branch, "main"])?;
                // Both inputs have CRLF, but no ancestor supplies an EOL.
                fs::write(root.join("added"), format!("shared\r\n{branch}\r\n"))?;
            }
            for (name, versions) in examples {
                let lines = versions[i]
                    .as_bytes()
                    .iter()
                    .flat_map(|&c| [c, b'\n'])
                    .collect::<Vec<_>>();
                fs::write(root.join(name), lines)?;
            }
            commit(root)?;
        }
        check_merge(root)?;
    }
    Ok(())
}

#[test]
fn directory_move_onto_an_identical_addition() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::create_dir(root.join("old"))?;
        fs::write(root.join("old/fixture"), b"old\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "left"])?;
        git(root, &["mv", "old", "new"])?;
        fs::write(root.join("new/added"), b"identical\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "right", "main"])?;
        fs::write(root.join("old/added"), b"identical\n")?;
        commit(root)?;
        check_merge(root)?;
    }
    Ok(())
}

#[test]
fn competing_renames_and_already_resolved_split_destination() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        // Both destinations score 99 percent. The later one retains one
        // more byte and must win before rounding to displayed percentages.
        let prefix = "common line\n".repeat(110);
        fs::write(root.join("old"), format!("{prefix}original\n"))?;
        commit(root)?;
        git(root, &["switch", "-qc", "left"])?;
        fs::remove_file(root.join("old"))?;
        fs::write(root.join("a"), format!("{prefix}123456789\n"))?;
        fs::write(root.join("z"), format!("{prefix}12345678\n"))?;
        commit(root)?;
        git(root, &["switch", "-qc", "right", "main"])?;
        fs::remove_file(root.join("old"))?;
        fs::write(root.join("a"), format!("{prefix}123456789\n"))?;
        commit(root)?;
        check_merge(root)?;
    }
    Ok(())
}

fn success(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let got = rgit(root, args)?;
    assert!(
        got.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    Ok(got.stdout)
}

fn reports(root: &Path) -> Result {
    for reverse in [false, true] {
        let mut args = vec!["apply", "--stat", "--numstat", "--summary", "patch"];
        if reverse {
            args.insert(1, "-R");
        }
        assert_eq!(
            String::from_utf8(success(root, &args)?)?,
            String::from_utf8(git(root, &args)?.stdout)?
        );
    }
    Ok(())
}

#[test]
fn literal_delta_rename_and_late_nul_round_trip() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut large = (0..=255).cycle().take(32768).collect::<Vec<u8>>();
        fs::write(root.join("old"), &large)?;
        fs::write(root.join("removed"), b"\0deleted")?;
        let text = "plain line\n".repeat(12000);
        fs::write(root.join("text"), format!("before\n{text}\0after\n"))?;
        commit(root)?;
        let base = git(root, &["write-tree"])?.stdout;
        fs::rename(root.join("old"), root.join("new"))?;
        large[111..117].fill(42);
        fs::write(root.join("new"), &large)?;
        fs::remove_file(root.join("removed"))?;
        fs::write(root.join("created"), b"\0new")?;
        fs::write(root.join("text"), format!("changed\n{text}\0after\n"))?;
        git(root, &["add", "-A"])?;
        let tree = git(root, &["write-tree"])?.stdout;
        let patch = git(
            root,
            &["diff", "--cached", "-M", "--binary", "--full-index"],
        )?
        .stdout;
        for token in ["delta ", "literal ", "rename from old", "@@ "] {
            assert!(
                patch.windows(token.len()).any(|b| b == token.as_bytes()),
                "{token}"
            );
        }
        fs::write(root.join("patch"), patch)?;
        git(root, &["reset", "--hard", "-q"])?;
        reports(root)?;
        for target in ["--cached", "--index", "--binary"] {
            let index = fs::read(root.join(".git/index"))?;
            success(root, &["apply", target, "--check", "patch"])?;
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert!(root.join("old").exists());
            success(root, &["apply", target, "patch"])?;
            if target != "--cached" {
                assert_eq!(fs::read(root.join("new"))?, large);
                assert_eq!(fs::read(root.join("created"))?, b"\0new");
                assert!(!root.join("removed").exists());
                assert_eq!(
                    fs::read(root.join("text"))?,
                    format!("changed\n{text}\0after\n").as_bytes()
                );
            } else {
                assert!(root.join("old").exists());
            }
            assert_eq!(
                &git(root, &["write-tree"])?.stdout,
                if target == "--binary" { &base } else { &tree }
            );
            success(root, &["apply", target, "--reverse", "patch"])?;
            assert_eq!(git(root, &["write-tree"])?.stdout, base);
            git(root, &["diff", "--exit-code"])?;
        }
    }
    Ok(())
}

#[test]
fn copies_keep_the_original_binary_source_and_mode() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let before = (0..=255).cycle().take(8192).collect::<Vec<u8>>();
        fs::write(root.join("a"), &before)?;
        commit(root)?;
        let mut after = before.clone();
        after.extend_from_slice(b"appended");
        fs::write(root.join("b"), &after)?;
        git(root, &["add", "b"])?;
        git(root, &["update-index", "--chmod=+x", "b"])?;
        let tree = git(root, &["write-tree"])?.stdout;
        let patch = git(
            root,
            &["diff", "--cached", "--binary", "--find-copies-harder", "-C"],
        )?
        .stdout;
        assert!(patch.windows(10).any(|b| b == b"copy from "));
        git(root, &["reset", "--hard", "-q"])?;
        let index = fs::read(root.join(".git/index"))?;
        let marker = b"GIT binary patch";
        let end = patch
            .windows(marker.len())
            .position(|line| line == marker)
            .ok_or("missing payload")?;
        fs::write(root.join("patch"), &patch[..end])?;
        for args in [
            &["apply", "--check", "--index", "patch"][..],
            &["apply", "--index", "patch"],
        ] {
            assert!(!rgit(root, args)?.status.success());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert!(!root.join("b").exists());
        }
        let unchanged = b"diff --git a/a b/b\nsimilarity index 100%\ncopy from a\ncopy to b\n";
        fs::write(root.join("patch"), unchanged)?;
        success(root, &["apply", "--index", "patch"])?;
        assert_eq!(fs::read(root.join("b"))?, before);
        git(root, &["reset", "--hard", "-q"])?;
        fs::write(root.join("patch"), patch)?;
        success(root, &["apply", "--cached", "--3way", "patch"])?;
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
        assert!(!root.join("b").exists());
        git(root, &["reset", "--hard", "-q"])?;
        reports(root)?;
        success(root, &["apply", "--index", "patch"])?;
        assert_eq!(fs::read(root.join("a"))?, before);
        assert_eq!(fs::read(root.join("b"))?, after);
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
        // Reverse swaps the copy endpoints. The original destination is
        // still present after the reverse copy, and neither direction may
        // overwrite an existing file at the other endpoint.
        let reverse = ["apply", "--cached", "-R", "patch"];
        assert!(!git_command(root).args(reverse).output()?.status.success());
        assert!(!rgit(root, &reverse)?.status.success());
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
        git(root, &["update-index", "--force-remove", "a"])?;
        git(root, &reverse)?;
        let expected = git(root, &["write-tree"])?.stdout;
        git(root, &["update-index", "--force-remove", "a"])?;
        success(root, &reverse)?;
        assert_eq!(git(root, &["write-tree"])?.stdout, expected);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn reverse_delta_recovers_after_worktree_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut bytes = (0..=255).cycle().take(8192).collect::<Vec<u8>>();
        fs::write(root.join("bin"), &bytes)?;
        commit(root)?;
        let original = git(root, &["write-tree"])?.stdout;
        let before = bytes.clone();
        bytes[99..110].fill(66);
        fs::write(root.join("bin"), &bytes)?;
        let patch = git(root, &["diff", "--binary"])?.stdout;
        assert!(patch.windows(6).any(|b| b == b"delta "));
        fs::write(root.join("patch"), patch)?;
        git(root, &["add", "bin"])?;
        let args = ["apply", "--index", "-R", "patch"];
        crate::lifecycle_support::crash::crash(root, &args, "apply.worktree-published")?;
        assert_eq!(fs::read(root.join("bin"))?, before);
        assert_eq!(git(root, &["show", ":bin"])?.stdout, bytes);
        assert!(root.join(".git/rgit-apply").exists());
        success(root, &args)?;
        assert_eq!(git(root, &["write-tree"])?.stdout, original);
        assert!(!root.join(".git/rgit-apply").exists());
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn streamed_binary_copy_plan_is_atomic_and_replayable() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let original = (0..=255).cycle().take(16384).collect::<Vec<u8>>();
        fs::write(root.join("src"), &original)?;
        commit(root)?;
        let before = git(root, &["ls-files", "-s"])?.stdout;
        let mut copy = original.clone();
        copy[250..300].fill(17);
        fs::write(root.join("copy"), &copy)?;
        fs::write(root.join("literal"), b"\0new image")?;
        git(root, &["add", "-A"])?;
        let after = git(root, &["write-tree"])?.stdout;
        let staged = git(root, &["ls-files", "-s"])?.stdout;
        let diff = git(
            root,
            &["diff", "--cached", "--binary", "-C", "--find-copies-harder"],
        )?
        .stdout;
        for text in ["copy from src", "delta ", "literal "] {
            assert!(diff.windows(text.len()).any(|s| s == text.as_bytes()));
        }
        // Split the first Git header across the 8 MiB read boundary.
        let mut input = vec![b'x'; 8 * 1024 * 1024 - 5];
        input.push(b'\n');
        input.extend_from_slice(&diff);
        let patch = root.join(".git/input");
        let args = ["apply", "--index", ".git/input"];
        git(root, &["reset", "--hard", "-q"])?;
        let index = fs::read(root.join(".git/index"))?;
        let mut damaged = input.clone();
        let marker = b"literal 0\n";
        let last = damaged
            .windows(marker.len())
            .rposition(|s| s == marker)
            .ok_or("missing reverse")?;
        damaged[last + marker.len() + 1] = b':';
        fs::write(&patch, damaged)?;
        assert!(!rgit(root, &args)?.status.success());
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert!(!root.join("copy").exists() && !root.join("literal").exists());
        assert!(!root.join(".git/index.lock").exists() && !root.join(".git/rgit-apply").exists());
        fs::write(&patch, input)?;
        for cut in [
            "apply.journal-published",
            "apply.worktree-published",
            "apply.index-published",
        ] {
            git(root, &["reset", "--hard", "-q"])?;
            crash(root, &args, cut)?;
            let projected = cut != "apply.journal-published";
            assert_eq!(fs::read(root.join("src"))?, original);
            assert_eq!(root.join("copy").exists(), projected);
            assert_eq!(root.join("literal").exists(), projected);
            // write-tree can refresh the index, invalidating the journal's CAS.
            let entries = git(root, &["ls-files", "-s"])?.stdout;
            assert_eq!(
                &entries,
                if cut == "apply.index-published" {
                    &staged
                } else {
                    &before
                }
            );
            success(root, &args)?;
            assert_eq!(git(root, &["write-tree"])?.stdout, after);
            assert_eq!(fs::read(root.join("src"))?, original);
            assert_eq!(fs::read(root.join("copy"))?, copy);
            assert_eq!(fs::read(root.join("literal"))?, b"\0new image");
            assert!(!root.join(".git/rgit-apply").exists());
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn dense_merge_crashes_preserve_the_old_tip_and_allow_abort() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        for name in ["main", "left", "right"] {
            if name != "main" {
                git(root, &["switch", "-qc", name, "main"])?;
            }
            let mut data = String::new();
            for n in 0..3200 {
                data.push_str(&format!("{name}-{n}\nshared-{n}\n"));
            }
            fs::write(root.join("dense"), data)?;
            commit(root)?;
        }
        let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
        let old = git(root, &["ls-files", "-s"])?.stdout;
        let file = fs::read(root.join("dense"))?;
        let args = [
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "right",
            "left",
        ];
        crash(root, &args, "object.before-publish")?;
        assert_eq!(git(root, &["ls-files", "-s"])?.stdout, old);
        check_merge(root)?;
        crash(root, &["merge", "left"], "integration.stopped")?;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, tip);
        assert_eq!(
            git(root, &["ls-files", "-u"])?
                .stdout
                .iter()
                .filter(|&&b| b == b'\n')
                .count(),
            3
        );
        success(root, &["merge", "--abort"])?;
        assert_eq!(git(root, &["ls-files", "-s"])?.stdout, old);
        assert_eq!(fs::read(root.join("dense"))?, file);
        assert!(!root.join(".git/rgit-integration").exists());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_binary_apply_merge_and_archive() -> Result {
    use crate::lifecycle_write_gates::apfs;
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let dir = init(hash)?;
            let root = dir.path();
            let path = root.join("mapped");
            let data = (0..=255).cycle().take(8192).collect::<Vec<u8>>();
            fs::write(&path, &data)?;
            commit(root)?;
            git(root, &["switch", "-qc", "incoming"])?;
            let mut new = data.clone();
            new[300..370].fill(42);
            fs::write(&path, new)?;
            fs::write(
                root.join(".git/patch"),
                git(root, &["diff", "--binary"])?.stdout,
            )?;
            commit(root)?;
            git(root, &["switch", "-q", "main"])?;
            let image = fs::read(root.join(".git/index"))?;
            let archive = git(root, &["archive", "HEAD"])?.stdout;
            let command = |args: &[&str]| {
                let mut cmd = vec![
                    env!("CARGO_BIN_EXE_rgit").to_owned(),
                    "-C".to_owned(),
                    root.display().to_string(),
                ];
                cmd.extend(args.iter().map(|arg| arg.to_string()));
                cmd
            };
            let evidence = apfs::map_and_run(
                root,
                phase,
                1_700_000_000,
                &[
                    command(&["apply", "--index", ".git/patch"]),
                    command(&["merge", "incoming"]),
                    command(&["archive", "-o", "out", "HEAD"]),
                ],
            )?;
            if let Some(reason) = evidence.skipped {
                assert!(std::env::var_os("CI").is_none(), "{reason}");
                eprintln!("{reason}");
                continue;
            }
            assert_eq!(evidence.results[0].0, 1, "{:?}", evidence.results);
            assert_eq!(
                evidence.results[0].1,
                "error: mapped: does not match index\n"
            );
            assert_ne!(evidence.results[1].0, 0, "{:?}", evidence.results);
            assert_eq!(evidence.results[2].0, 0, "{:?}", evidence.results);
            assert_eq!(fs::read(root.join("out"))?, archive);
            assert_eq!(
                fs::read(&path)?,
                data.iter().map(|b| b ^ 1).collect::<Vec<_>>()
            );
            assert_eq!(fs::read(root.join(".git/index"))?, image);
            assert!(!root.join(".git/rgit-apply").exists());
            eprintln!("PASS APFS {phase} {hash} {}", evidence.stat);
        }
    }
    Ok(())
}

#[test]
fn late_nul_in_changed_text_is_data_only_inside_a_hunk() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let path = root.join("f");
        // The first NUL is at byte offset 8000 in both images.
        let prefix = "x\n".repeat(4000);
        let old = format!("{prefix}\0old\n");
        let new = format!("{prefix}\0new\n");
        fs::write(&path, &old)?;
        commit(root)?;
        fs::write(&path, &new)?;
        let patch = git(root, &["diff", "--binary"])?.stdout;
        assert!(patch.windows(5).any(|w| w == b"+\0new"));
        fs::write(root.join("patch"), &patch)?;
        git(root, &["reset", "--hard", "-q"])?;
        git(root, &["apply", "--check", "--index", "patch"])?;
        success(root, &["apply", "--index", "patch"])?;
        assert_eq!(fs::read(&path)?, new.as_bytes());
        assert_eq!(git(root, &["show", ":f"])?.stdout, new.as_bytes());
        success(root, &["apply", "-R", "--index", "patch"])?;
        assert_eq!(fs::read(&path)?, old.as_bytes());
        for malformed in [
            b"--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-x\n+\0\n x\n x\n".to_vec(),
            [b"bad\0header\n".as_slice(), &patch].concat(),
            [patch.as_slice(), b"bad\0trailer\n"].concat(),
        ] {
            fs::write(root.join("patch"), malformed)?;
            assert!(!rgit(root, &["apply", "--index", "patch"])?.status.success());
            assert_eq!(fs::read(&path)?, old.as_bytes());
        }
    }
    Ok(())
}
