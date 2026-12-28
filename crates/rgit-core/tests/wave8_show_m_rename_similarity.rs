//! PWR-1087. Span collisions affect which renames qualify, before rendering.
use crate::common::{Result, git};
use rgit_core::{DiffSource, Repository, log_show::HistoryDiff};
use std::fs;

#[test]
fn colliding_spans_cross_the_rename_threshold() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", &format!("--object-format={hash}")])?;
        // The two distinct lines occupy one bucket in Git. Only the
        // shorter line's 15 bytes count, once, even with two copies.
        let file = |line: &[u8], fill| {
            let mut body = b"012345678\n".repeat(74);
            body.extend_from_slice(line);
            body.resize(999, fill);
            body.push(b'\n');
            body
        };
        fs::write(
            root.join("old"),
            file(&b"left-xxxxxxxxxxx574\n".repeat(2), b'A'),
        )?;
        git(root, &["add", "old"])?;
        git(root, &["commit", "-qm", "before"])?;
        fs::remove_file(root.join("old"))?;
        fs::write(root.join("new"), file(b"right-yyyy3000\n", 0))?;
        git(root, &["add", "-A"])?;
        let repo = Repository::discover_history(root)?;
        for (threshold, expected) in [(50, Some(75)), (75, Some(75)), (76, None)] {
            let (rows, _) = repo.diff_with_options(
                DiffSource::HeadToIndex,
                &[],
                HistoryDiff::None,
                Some(threshold),
            )?;
            let pair = rows.iter().find_map(|row| row.rename.as_ref());
            assert_eq!(pair.map(|r| r.score), expected, "{hash} {threshold}");
            let oracle = git(
                root,
                &[
                    "diff",
                    "--cached",
                    "--name-status",
                    &format!("-M{threshold}%"),
                ],
            )?;
            assert_eq!(
                oracle.stdout.starts_with(b"R075\told\tnew\n"),
                pair.is_some()
            );
        }
    }
    Ok(())
}

#[test]
fn oversized_sources_cannot_hide_a_short_file_with_a_common_header() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    let header = "A common first line shared by every file\n";
    for i in 0..20 {
        fs::write(
            root.join(format!("early-{i}")),
            format!("{header}{}\n", "long".repeat(50)),
        )?;
    }
    fs::write(root.join("last"), format!("{header}old\n"))?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "before"])?;
    git(root, &["rm", "-q", "early-*", "last"])?;
    fs::write(root.join("new"), format!("{header}changed\n"))?;
    git(root, &["add", "new"])?;
    let repo = Repository::discover_history(root)?;
    let (rows, _) =
        repo.diff_with_options(DiffSource::HeadToIndex, &[], HistoryDiff::None, Some(50))?;
    let pair = rows
        .iter()
        .find_map(|r| r.rename.as_ref())
        .ok_or("lost eligible source")?;
    assert_eq!(pair.from, b"last");
    let expected = git(
        root,
        &["diff", "--cached", "--name-status", "--diff-filter=R"],
    )?;
    assert_eq!(
        expected.stdout,
        format!("R{:03}\tlast\tnew\n", pair.score).as_bytes()
    );
    Ok(())
}
