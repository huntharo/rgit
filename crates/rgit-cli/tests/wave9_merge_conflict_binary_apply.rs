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
