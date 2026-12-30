//! A growing cold tail and growing unchanged tree must not multiply range work.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
    write::fast_io::ExportOptions,
};
use std::{
    io::{self, Write},
    process::Stdio,
};

#[derive(Default)]
struct Sink {
    total: usize,
    largest: usize,
}

impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.total += data.len();
        self.largest = self.largest.max(data.len());
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn bounded_history_costs_one_snapshot_plus_changed_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        for n in [8, 16, 32] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            git(
                root,
                &["init", "--bare", "-qb", "main", "--object-format", hash],
            )?;
            let mut child = git_command(root)
                .args(["fast-import", "--quiet"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("no fast-import input")?;
            let bytes = 1024 * 1024;
            writeln!(input, "blob\nmark :1\ndata {bytes}")?;
            input.write_all(&vec![b'x'; bytes])?;
            writeln!(input)?;
            for i in 0..n * 17 {
                writeln!(
                    input,
                    "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nx",
                    1700000000 + i
                )?;
                if i == 0 {
                    for j in 0..n {
                        writeln!(input, "M 100644 :1 cold/{j}/file-{j}")?;
                    }
                }
                writeln!(input, "M 100644 inline hot\ndata 4\n{i:04}\n")?;
            }
            drop(input);
            assert!(child.wait()?.success());
            git(root, &["commit-graph", "write", "--reachable"])?;
            let repo = Repository::discover_history(root)?;
            let base = format!("HEAD~{n}");
            let range = format!("{base}..HEAD");
            reset_hotpath_counters();
            let mut sink = Sink::default();
            repo.fast_export(
                &ExportOptions {
                    revisions: &[BStr::new(range.as_bytes())],
                    ..Default::default()
                },
                &mut sink,
                io::sink(),
            )?;
            let w = hotpath_counters();
            assert!(
                (bytes..bytes + 65536).contains(&sink.total),
                "{}",
                sink.total
            );
            assert!(sink.largest <= 128 * 1024, "{}", sink.largest);
            assert!(
                w.odb_tree_reads <= 5 * n + 4 && w.odb_commit_reads <= 5 * n + 16,
                "{w:?}"
            );
            assert_eq!(w.odb_blob_reads, n + 1, "{w:?}");

            reset_hotpath_counters();
            let listing = repo.rev_list(
                &[BStr::new("HEAD")],
                &RevListOptions {
                    objects: true,
                    read_grafts: true,
                    max_count: Some(n),
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let w = hotpath_counters();
            assert_eq!(listing.commits.len(), n);
            assert_eq!(w.rev_list_tree_reads, 2 * n + 1, "{w:?}");
            assert_eq!(w.odb_blob_reads, 0, "{w:?}");

            reset_hotpath_counters();
            let pack = repo.create_bundle(&[range.into_bytes()])?;
            let w = hotpath_counters();
            assert!(pack.len() < 65536);
            assert_eq!(w.rev_list_tree_reads, 2 * n + 2, "{w:?}");
            assert!(
                w.odb_blob_reads <= n && w.odb_commit_reads <= 2 * n + 16,
                "{w:?}"
            );

            reset_hotpath_counters();
            let picks = repo.cherry(Some(BStr::new(base.as_bytes())), None, None, false)?;
            let w = hotpath_counters();
            assert_eq!(picks.len(), n);
            assert!(picks.iter().all(|row| !row.equivalent));
            assert_eq!((w.odb_tree_reads, w.odb_blob_reads), (0, 0));
            assert!(
                w.graph_visited_nodes <= 3 * n + 4 && w.odb_commit_reads <= 2 * n + 16,
                "{w:?}"
            );
        }
    }
    Ok(())
}
