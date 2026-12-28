//! Count work on the same changed paths while growing the cold subtrees.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository, measure_status_perf,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

fn history(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    for (i, branch) in ["main", "left", "right"].into_iter().enumerate() {
        writeln!(
            input,
            "commit refs/heads/{branch}\nmark :{}\ncommitter A <a@a> 1700000000 +0000\ndata 1\nx",
            i + 1
        )?;
        if i == 0 {
            for path in ["hot/a", "hot/b"] {
                writeln!(input, "M 100644 inline {path}\ndata 4\nold\n")?;
            }
            for j in 0..n {
                writeln!(input, "M 100644 inline hot/cold/{j}/f\ndata 4\n{j:04}")?;
            }
        } else {
            let path = if i == 1 { "hot/a" } else { "hot/b" };
            writeln!(input, "from :1\nM 100644 inline {path}\ndata 4\nnew\n")?;
            for j in 0..n {
                writeln!(input, "M 100644 inline {branch}/{j}/new\ndata 4\n{j:04}")?;
            }
        }
        writeln!(input)?;
    }
    drop(input);
    assert!(child.wait()?.success());
    Ok(dir)
}

#[test]
fn merge_opens_only_diverging_directories() -> Result {
    for n in [8, 32, 128] {
        let dir = history(n)?;
        let root = dir.path();
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let (merged, counts) = measure_status_perf(|| {
            repo.merge_tree(
                BStr::new(b"left"),
                BStr::new(b"right"),
                Some(BStr::new(b"main")),
            )
        });
        let merged = merged?;
        assert!((6..=9).contains(&counts.tree_reads), "{n}: {counts:?}");
        let work = hotpath_counters();
        assert!(merged.conflicts.is_empty());
        assert!(
            work.odb_tree_reads <= 9 && work.tree_builds <= 2 && work.header_lookups <= 8,
            "{n}: {work:?}"
        );
        let oracle = git(root, &["merge-tree", "--write-tree", "left", "right"])?;
        assert_eq!(format!("{}\n", merged.id).as_bytes(), oracle.stdout);
    }
    Ok(())
}
