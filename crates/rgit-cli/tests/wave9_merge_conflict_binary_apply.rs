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
        fs::write(root.join("patch"), patch)?;
        git(root, &["reset", "--hard", "-q"])?;
        reports(root)?;
        success(root, &["apply", "--index", "patch"])?;
        assert_eq!(fs::read(root.join("a"))?, before);
        assert_eq!(fs::read(root.join("b"))?, after);
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
    }
    Ok(())
}

#[cfg(feature = "failpoints")]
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
        let interrupted = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("RGIT_FAILPOINT", "apply.worktree-published")
            .args(["apply", "--index", "-R", "patch"])
            .output()?;
        assert!(!interrupted.status.success());
        assert_eq!(fs::read(root.join("bin"))?, before);
        assert_eq!(git(root, &["show", ":bin"])?.stdout, bytes);
        assert!(root.join(".git/rgit-apply").exists());
        fs::remove_file(root.join(".git/index.lock"))?;
        success(root, &["apply", "--index", "-R", "patch"])?;
        assert_eq!(git(root, &["write-tree"])?.stdout, original);
        assert!(!root.join(".git/rgit-apply").exists());
    }
    Ok(())
}
