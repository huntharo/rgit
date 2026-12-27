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

use rgit_core::grep::{Binary, Options, Query, Token, no_index_with_options};

fn query(patterns: &[Vec<u8>]) -> Query<'_> {
    Query {
        binary: Binary::Text,
        threads: 1,
        recurse_submodules: false,
        patterns,
        fixed: false,
        extended: false,
        ignore_case: false,
        invert: false,
        word: false,
        without_match: false,
        summary: false,
        before: 0,
        after: 0,
        paths: &[],
        revisions: &[],
    }
}

#[test]
fn seeded_boolean_model_across_windows_files_and_inversion() -> Result {
    use Token::*;
    let dir = tempfile::tempdir()?;
    let patterns = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
    let mut seed = 0x51_03_10_19u64;
    let mut files = Vec::new();
    for file in 0..70 {
        let mut rows = Vec::new();
        let mut data = Vec::new();
        for _ in 0..(if file == 0 { 18000 } else { 5 }) {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let row = (seed >> 61) as u8;
            rows.push(row);
            data.extend_from_slice(&[
                if row & 1 != 0 { b'A' } else { b'-' },
                if row & 2 != 0 { b'b' } else { b'-' },
                if row & 4 != 0 { b'c' } else { b'-' },
                b'\n',
            ]);
        }
        let path = format!("{file:02}");
        std::fs::write(dir.path().join(&path), data)?;
        files.push((path.into_bytes(), rows));
    }
    let tokens = [Pattern, And, Not, Pattern, Or, Pattern];
    for threads in [1, 4] {
        for (all_match, invert) in [(false, false), (true, false), (true, true)] {
            let mut q = query(&patterns);
            q.threads = threads;
            q.invert = invert;
            q.ignore_case = true;
            let opts = Options {
                tokens: &tokens,
                all_match,
                ..Options::default()
            };
            let mut got = Vec::new();
            no_index_with_options(dir.path(), &q, &opts, |file| {
                got.push((
                    file.path,
                    file.lines.into_iter().map(|l| l.number).collect::<Vec<_>>(),
                ));
                Ok(())
            })?;
            let mut expected = Vec::new();
            for (path, rows) in &files {
                if all_match
                    && !(rows.iter().any(|r| r & 3 == 1) && rows.iter().any(|r| r & 4 != 0))
                {
                    continue;
                }
                let hits = rows
                    .iter()
                    .enumerate()
                    .filter(|&(_, &r)| (r & 3 == 1 || r & 4 != 0) != invert)
                    .map(|(i, _)| i + 1)
                    .collect::<Vec<_>>();
                if !hits.is_empty() {
                    expected.push((path.clone(), hits));
                }
            }
            assert_eq!(got, expected);
        }
    }
    Ok(())
}

#[test]
fn perl_unicode_and_byte_columns() -> Result {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("line"), "ßé ٤٢ x42\n")?;
    for (pattern, unicode, expected) in [
        (r"\w+", true, vec![(1, "ßé"), (6, "٤٢"), (11, "x42")]),
        (r"\d+", true, vec![(6, "٤٢"), (12, "42")]),
        (r"\w+", false, vec![(11, "x42")]),
        (r"(?i)(?<=É)\s", true, vec![(5, " ")]),
    ] {
        let patterns = [pattern.as_bytes().to_vec()];
        let opts = Options {
            unicode,
            perl: true,
            only_matching: true,
            column: true,
            ..Options::default()
        };
        let mut got = Vec::new();
        no_index_with_options(dir.path(), &query(&patterns), &opts, |file| {
            for line in file.lines {
                got.push((line.column.unwrap_or(0), line.bytes.to_vec()));
            }
            Ok(())
        })?;
        assert_eq!(
            got,
            expected
                .into_iter()
                .map(|(p, s)| (p, s.as_bytes().to_vec()))
                .collect::<Vec<_>>(),
            "{pattern}"
        );
    }
    Ok(())
}
