//! W12 lane 1 (PWR-1121). The header scan must name every stored object
//! once, agree with C Git on type, size and stored size, and do work that
//! grows with the number of records rather than with their contents.
use crate::common::{Result, git};
use rgit_core::{
    ObjectId, Repository,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{collections::BTreeSet, fs, io, path::Path};

const FORMAT: &str = "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)";

fn body(lines: usize, version: usize) -> String {
    (0..lines)
        .map(|line| format!("line {line}, version {}\n", version * (line % 5)))
        .collect()
}

fn commits(root: &Path, range: std::ops::Range<usize>) -> Result {
    for version in range {
        fs::write(root.join("rewritten"), body(150, version))?;
        fs::write(root.join(format!("added{version}")), body(20, version))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "next"])?;
    }
    Ok(())
}

fn scan(root: &Path, ordered: bool) -> Result<Vec<String>> {
    let repo = Repository::discover(root)?;
    let mut rows = Vec::new();
    let scanned = repo.scan_object_headers(ordered, &mut |id, info, disk| {
        rows.push(format!("{id} {} {} {disk}", info.kind.as_str(), info.size));
        Ok(())
    })?;
    assert!(scanned);
    Ok(rows)
}

fn oracle(root: &Path) -> Result<Vec<String>> {
    let out = git(root, &["cat-file", "--batch-all-objects", FORMAT])?.stdout;
    Ok(String::from_utf8(out)?.lines().map(str::to_owned).collect())
}

#[test]
fn header_scan_matches_git_for_loose_packed_and_duplicated_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "core.autocrlf", "false"])?;

        commits(root, 0..4)?;
        assert_eq!(scan(root, true)?, oracle(root)?, "{hash} loose");

        git(root, &["repack", "-qad"])?;
        commits(root, 4..8)?;
        git(root, &["tag", "-am", "annotated", "v1"])?;
        let expected = oracle(root)?;
        assert_eq!(scan(root, true)?, expected, "{hash} pack and loose");
        let mut unordered = scan(root, false)?;
        // Loose objects first, as C Git lists them.
        let loose = git(root, &["count-objects"])?.stdout;
        let loose: usize = String::from_utf8(loose)?
            .split(' ')
            .next()
            .ok_or("count")?
            .parse()?;
        let first: BTreeSet<_> = unordered[..loose].iter().cloned().collect();
        let stored = |row: &String| -> Result<bool> {
            let (name, _) = row.split_once(' ').ok_or("row")?;
            let (dir, file) = name.split_at(2);
            Ok(root.join(".git/objects").join(dir).join(file).exists())
        };
        for row in &first {
            assert!(stored(row)?, "{hash} {row}");
        }
        unordered.sort();
        assert_eq!(unordered, expected, "{hash} unordered");

        // A second pack that repeats the first, then loose copies of both.
        git(root, &["repack", "-qa"])?;
        commits(root, 8..10)?;
        let names = |rows: Vec<String>| -> Vec<String> {
            rows.iter()
                .map(|row| row.rsplit_once(' ').map_or("", |(head, _)| head).to_owned())
                .collect()
        };
        // Copies of one object can differ in stored size: compare the rest.
        let expected = names(oracle(root)?);
        assert_eq!(names(scan(root, true)?), expected, "{hash} duplicates");
        let mut unordered = names(scan(root, false)?);
        unordered.sort();
        assert_eq!(unordered, expected, "{hash} unordered duplicates");

        let repo = Repository::discover(root)?;
        let ids: BTreeSet<ObjectId> = repo.all_object_ids(false)?.into_iter().collect();
        assert_eq!(ids.len(), expected.len());
    }
    Ok(())
}

#[test]
fn header_scan_work_grows_with_records_not_chain_depth() -> Result {
    for ordered in [false, true] {
        let mut work = Vec::new();
        for n in [40, 80, 160] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            git(root, &["init", "-qb", "main"])?;
            commits(root, 0..n)?;
            git(root, &["repack", "-qad", "--depth=50", "--window=20"])?;
            let records = oracle(root)?.len();
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let mut seen = 0;
            assert!(repo.scan_object_headers(ordered, &mut |_, _, _| {
                seen += 1;
                Ok(())
            })?);
            let counters = hotpath_counters();
            assert_eq!(seen, records);
            assert_eq!(counters.pack_headers, records, "{counters:?}");
            assert_eq!(counters.pack_record_reads, 0, "{counters:?}");
            assert_eq!(counters.object_reads, 0, "{counters:?}");
            assert_eq!(counters.pack_verifies, 0, "{counters:?}");
            assert!(counters.delta_header_bytes > 0, "{counters:?}");
            work.push(counters.delta_header_bytes);
        }
        // Each delta contributes its two size fields, whatever its depth.
        assert!(work[2] <= 4 * work[0] + 64, "{ordered} {work:?}");
    }
    Ok(())
}

#[test]
fn header_scan_stops_at_the_first_visitor_error() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    commits(root, 0..3)?;
    git(root, &["repack", "-qad"])?;
    let repo = Repository::discover(root)?;
    for ordered in [false, true] {
        let mut visits = 0;
        let result = repo.scan_object_headers(ordered, &mut |_, _, _| {
            visits += 1;
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "reader left"))
        });
        assert!(result.is_err());
        assert_eq!(visits, 1);
    }
    Ok(())
}
