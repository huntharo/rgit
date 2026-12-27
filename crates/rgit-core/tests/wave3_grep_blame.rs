//! Deterministic operation budgets and independent selection models.
use std::{io::Write, process::Stdio};

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    store::{hotpath_counters, reset_hotpath_counters},
};

#[test]
fn new_symlink_uses_constant_work_as_history_grows() -> Result {
    for depth in [10, 20, 40] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "--bare", "-b", "main"])?;
        let mut import = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stream = import.stdin.take().ok_or("missing stdin")?;
        for i in 0..=depth {
            writeln!(
                stream,
                "commit refs/heads/main\ncommitter A <a@b> {} +0000\ndata 1\nx",
                1_500_000_000 + i
            )?;
            if i == depth {
                writeln!(stream, "M 120000 inline docs/link\ndata 6\nREADME")?;
            } else {
                writeln!(stream, "M 100644 inline unrelated\ndata 1\nx")?;
            }
        }
        drop(stream);
        assert!(import.wait()?.success());
        git(root, &["commit-graph", "write", "--reachable"])?;
        // Make any accidental graph open observable. No row or checksum
        // should be read for the new link. A real walk must reject damage.
        let graph = root.join("objects/info/commit-graph");
        std::fs::rename(&graph, root.join("saved-graph"))?;
        std::fs::write(graph, b"broken")?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let blame = repo.blame(Some(BStr::new("HEAD")), b"docs/link", None)?;
        let work = hotpath_counters();
        assert_eq!(blame.lines.len(), 1);
        assert_eq!(blame.lines[0].text, b"README");
        assert!(!blame.origins[0].boundary);
        assert!(blame.origins[0].previous.is_none());
        assert!(
            work.odb_commit_reads <= 3
                && work.odb_tree_reads <= 6
                && work.odb_blob_reads <= 1
                && work.blame_tree_scans == 3,
            "depth={depth} {work:?}"
        );
        assert!(
            repo.blame(Some(BStr::new("HEAD")), b"unrelated", None)
                .is_err()
        );
    }
    Ok(())
}
