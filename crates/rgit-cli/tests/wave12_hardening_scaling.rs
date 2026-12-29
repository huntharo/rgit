//! Wave 12 hardening (scaling). Each probe runs one real command in process
//! at n, 2n and 4n along one dimension, with the others held still, and
//! bounds a deterministic work counter. No probe reads a clock. C Git
//! decides every answer, and each test names the regression it would catch.
use crate::support::{Result, git, git_command};
use rgit_core::store::{HotpathCounters, hotpath_counters, reset_hotpath_counters};
use std::{collections::BTreeSet, fmt::Write as _, fs, path::Path};

fn run(root: &Path, args: &[&str], stdin: &[u8]) -> (rgit_cli::RunOutput, HotpathCounters) {
    reset_hotpath_counters();
    let output = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env: vec![
            ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
            (
                "GIT_CONFIG_GLOBAL".into(),
                Some(root.join("no-global-config").into_os_string()),
            ),
        ],
        stdin: stdin.to_vec(),
    });
    (output, hotpath_counters())
}

fn ok(root: &Path, args: &[&str], stdin: &[u8]) -> (Vec<u8>, HotpathCounters) {
    let (output, work) = run(root, args, stdin);
    assert_eq!(
        output.status_code,
        0,
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (output.stdout, work)
}

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn import(root: &Path, stream: &str) -> Result {
    let imported = crate::wave6_support::pipe(
        // Below 100 objects fast-import would write loose files instead.
        git_command(root).args(["-c", "fastimport.unpackLimit=1", "fast-import", "--quiet"]),
        stream.as_bytes(),
    )?;
    assert!(imported.status.success(), "{imported:?}");
    Ok(())
}

fn numbered(lines: usize, changed: usize) -> String {
    (0..lines).fold(String::new(), |mut text, line| {
        let _ = writeln!(
            text,
            "line {line} of a file, revision {}",
            changed * (line % 7)
        );
        text
    })
}

/// `(loose, in-pack)` of `git count-objects -v`. The second counts a record
/// once for every pack that stores it.
fn stored(root: &Path) -> Result<(usize, usize)> {
    let counts = String::from_utf8(git(root, &["count-objects", "-v"])?.stdout)?;
    let field = |name: &str| -> Result<usize> {
        let line = counts.lines().find_map(|line| line.strip_prefix(name));
        Ok(line.ok_or("count-objects field")?.trim().parse()?)
    };
    Ok((field("count:")?, field("in-pack:")?))
}

fn sorted_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<_> = bytes.split(|&byte| byte == b'\n').collect();
    lines.sort();
    lines
}

/// Growth from the first to the last of three doublings stays near 4x.
fn linear(work: &[usize], slack: usize, context: &str) {
    assert!(
        work[2] <= 4 * work[0] + slack && work[1] <= 2 * work[0] + slack,
        "{context}: {work:?} grows faster than its dimension"
    );
}

/// Work that must not follow the dimension at all.
fn flat(work: &[usize], slack: usize, context: &str) {
    let (low, high) = (work.iter().min(), work.iter().max());
    assert!(
        high.copied().unwrap_or(0) <= low.copied().unwrap_or(0) + slack,
        "{context}: {work:?} follows a dimension it should ignore"
    );
}

// ---------------------------------------------------------------------
// PWR-1121: cat-file --batch-all-objects --batch-check
// ---------------------------------------------------------------------

/// The header scan along three dimensions, in name order and unordered:
/// packs that repeat each other's objects, loose objects, and the size of
/// the stored blobs.
///
/// Its work is one header per stored record and one probe per loose file.
/// It never inflates an object, reads a whole record or hashes a pack, and
/// a blob sixteen times larger costs the same.
///
/// Catches: scanning every pack once per pack (quadratic in packs), looking
/// each listed name up again (an object read per row), and inflating
/// payloads to learn a size (work that follows blob bytes).
#[test]
fn header_scan_work_follows_stored_records_not_packs_squared_or_blob_bytes() -> Result {
    const ARGS: [&str; 3] = ["cat-file", "--batch-check", "--batch-all-objects"];
    let scan = |root: &Path, unordered: bool| -> Result<HotpathCounters> {
        let mut args = ARGS.to_vec();
        if unordered {
            args.push("--unordered");
        }
        let expected = git(root, &args)?.stdout;
        let (actual, work) = ok(root, &args, b"");
        assert_eq!(sorted_lines(&actual), sorted_lines(&expected), "{args:?}");
        if !unordered {
            assert_eq!(actual, expected);
        }
        assert_eq!(work.object_reads, 0, "{args:?} {work:?}");
        assert_eq!(work.pack_record_reads, 0, "{args:?} {work:?}");
        assert_eq!(work.pack_verifies, 0, "{args:?} {work:?}");
        assert_eq!(work.streamed_blob_bytes, 0, "{args:?} {work:?}");
        Ok(work)
    };
    for hash in ["sha1", "sha256"] {
        for unordered in [false, true] {
            // Packs: each new pack repeats every object of the ones before.
            let mut headers = Vec::new();
            let mut table = Vec::new();
            for packs in [2, 4, 8] {
                let dir = init(hash)?;
                let root = dir.path();
                for version in 0..packs {
                    fs::write(root.join("rewritten"), numbered(120, version))?;
                    fs::write(root.join(format!("added{version}")), numbered(20, version))?;
                    git(root, &["add", "."])?;
                    git(root, &["commit", "-qm", "next"])?;
                    git(root, &["repack", "-qa"])?;
                }
                let (loose, records) = stored(root)?;
                let listed = git(root, &ARGS)?.stdout;
                let distinct = sorted_lines(&listed).len() - 1;
                let work = scan(root, unordered)?;
                // Never more than one header per stored record, repeats
                // included, and at least one per distinct object.
                assert!(
                    (distinct - loose..=records).contains(&work.pack_headers),
                    "{hash} packs={packs}: {work:?} of {records} records"
                );
                assert!(work.delta_header_bytes <= 64 * records, "{work:?}");
                table.push((packs, records, distinct, work.pack_headers));
                headers.push(work.pack_headers * 1000 / records);
            }
            eprintln!("{hash} unordered={unordered} (packs, records, objects, headers): {table:?}");
            // Headers per stored record do not rise with the pack count.
            flat(&headers, 0, "headers per thousand records");

            // Loose objects.
            let mut probes = Vec::new();
            for loose in [40, 80, 160] {
                let dir = init(hash)?;
                let root = dir.path();
                for number in 0..loose {
                    fs::write(root.join(format!("f{number}")), format!("loose {number}\n"))?;
                }
                git(root, &["add", "."])?;
                let work = scan(root, unordered)?;
                assert_eq!(work.loose_header_probes, stored(root)?.0, "{hash} {work:?}");
                assert_eq!(work.pack_headers, 0, "{hash} {work:?}");
                probes.push(work.loose_header_probes);
            }
            eprintln!("{hash} unordered={unordered} loose probes: {probes:?}");
            assert_eq!(probes, [40, 80, 160]);

            // Blob bytes, packed as full records and as deltas.
            let mut bytes = Vec::new();
            for size in [1, 4, 16] {
                let dir = init(hash)?;
                let root = dir.path();
                for version in 0..6 {
                    fs::write(root.join("large"), numbered(400 * size, version))?;
                    git(root, &["add", "."])?;
                    git(root, &["commit", "-qm", "next"])?;
                }
                git(root, &["repack", "-qad"])?;
                let work = scan(root, unordered)?;
                assert_eq!(work.pack_headers, stored(root)?.1, "{hash} {work:?}");
                bytes.push(work.delta_header_bytes);
            }
            eprintln!("{hash} unordered={unordered} delta header bytes by blob size: {bytes:?}");
            // Two size fields per delta, whatever it expands to.
            flat(&bytes, 64, "delta header bytes");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1122: pack-objects --revs, sparse reuse and --filter=blob:none
// ---------------------------------------------------------------------

/// A strictly valid pack's object names.
fn strict_names(root: &Path, pack: &[u8], name: &str) -> Result<BTreeSet<String>> {
    let path = root.join(".git").join(format!("{name}.pack"));
    fs::write(&path, pack)?;
    let index = path.with_extension("idx");
    let (pack, index) = (path.to_str().ok_or("path")?, index.to_str().ok_or("path")?);
    git(root, &["index-pack", "--strict", "-o", index, pack])?;
    let rows = String::from_utf8(git(root, &["verify-pack", "-v", index])?.stdout)?;
    Ok(rows
        .lines()
        .map(|row| row.split_ascii_whitespace().collect::<Vec<_>>())
        .filter(|row| matches!(row.get(1), Some(&("commit" | "tree" | "blob" | "tag"))))
        .map(|row| row[0].to_owned())
        .collect())
}

fn listed(root: &Path, range: &[&str], filter: Option<&str>) -> Result<BTreeSet<String>> {
    let mut args = vec!["rev-list", "--objects"];
    args.extend(filter);
    args.extend(range);
    let rows = String::from_utf8(git(root, &args)?.stdout)?;
    Ok(rows
        .lines()
        .filter_map(|row| row.split(' ').next())
        .map(str::to_owned)
        .collect())
}

/// A pack that holds `unrelated` blobs on a branch of their own, `store`,
/// and one history for each `(branch, commits, files)`: a root, then
/// `commits` commits that each rewrite `files` files. A second pack holds
/// one commit on `other`, since a repository with a single pack and nothing
/// loose is packed by another route, which reads that whole pack whatever
/// the range. Nothing is checked out.
fn layered(root: &Path, unrelated: usize, histories: &[(&str, usize, usize)]) -> Result {
    let mut stream = String::from(
        "commit refs/heads/store\ncommitter Test <test@example.invalid> 1767225600 +0000\n\
         data 6\nstore\n",
    );
    for blob in 0..unrelated {
        let data = format!("blob {blob}\n");
        write!(
            stream,
            "M 100644 inline d{}/f{blob}\ndata {}\n{data}",
            blob / 256,
            data.len()
        )?;
    }
    stream.push('\n');
    for &(branch, commits, files) in histories {
        for commit in 0..=commits {
            let message = format!("c{commit}");
            write!(
                stream,
                "commit refs/heads/{branch}\ncommitter Test <test@example.invalid> {} +0000\n\
                 data {}\n{message}\n",
                1_767_225_700 + commit,
                message.len()
            )?;
            for file in 0..files {
                let data = format!("{branch}\n{}", numbered(60 + file, commit));
                write!(
                    stream,
                    "M 100644 inline src/f{file}\ndata {}\n{data}",
                    data.len()
                )?;
            }
            stream.push('\n');
        }
    }
    import(root, &stream)?;
    import(
        root,
        "commit refs/heads/other\ncommitter Test <test@example.invalid> 1767225600 +0000\n\
         data 6\nother\nM 100644 inline other\ndata 6\nother\n\n",
    )?;
    assert_eq!(stored(root)?.0, 0, "the fixture must be packed");
    assert_eq!(pack_sizes(root)?.len(), 2);
    Ok(())
}

/// The size of every pack, largest first.
fn pack_sizes(root: &Path) -> Result<Vec<usize>> {
    let mut sizes = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "pack") {
            sizes.push(fs::metadata(path)?.len() as usize);
        }
    }
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    Ok(sizes)
}

/// Packs a range, checks the pack against C Git's listing, and returns the
/// work with the number of objects selected.
fn pack_range(
    root: &Path,
    range: &[&str],
    flags: &[&str],
    name: &str,
) -> Result<(HotpathCounters, usize)> {
    let args = [&["pack-objects", "--stdout", "--revs", "-q"], flags].concat();
    let input = range.join("\n") + "\n";
    let (pack, work) = ok(root, &args, input.as_bytes());
    let filter = flags.iter().copied().find(|f| f.starts_with("--filter"));
    let selected = listed(root, range, filter)?;
    assert_eq!(
        strict_names(root, &pack, name)?,
        selected,
        "{range:?} {flags:?}"
    );
    Ok((work, selected.len()))
}

/// Record reads of a record by record reuse: at least one per selected
/// object, or the route under test did not run, and a small multiple of
/// the selection at most.
fn reads_follow_selection(work: &HotpathCounters, selected: usize, context: &str) {
    assert!(
        (selected..=READS_PER_SELECTED * selected + READS_BELOW_RANGE)
            .contains(&work.pack_record_reads),
        "{context}: {work:?} for {selected} selected objects"
    );
}

/// The walk reads a selected object, the copy reads its stored record, and
/// the check of a delta reads its base. Measured: between 2.5 and 4.9 where
/// no chain leaves the range.
const READS_PER_SELECTED: usize = 6;

/// A delta whose base lies below the range is rebuilt from the chain under
/// it, once. fast-import chains at most 50 deep, and this allows two such
/// chains: measured, at most 56 reads more than the same range on a root.
const READS_BELOW_RANGE: usize = 100;

/// A small range above a growing store, all in one pack. The pack's index
/// is large enough to be consulted by position, so the range takes the
/// record by record reuse.
///
/// Its record reads, and the blobs a blobless pack touches, depend on the
/// range alone: 40,000, 80,000 or 160,000 unrelated stored objects cost the
/// same, and no pack is hashed whole.
///
/// Catches: hashing the store's pack to trust one record (bytes that follow
/// the store), reading neighbours or the whole index per selected record,
/// and reading blobs that `--filter=blob:none` leaves out.
#[test]
fn small_range_pack_work_ignores_the_size_of_the_store() -> Result {
    const RANGE: [&str; 2] = ["main", "^main~4"];
    let variants: [&[&str]; 3] = [&[], &["--delta-base-offset"], &["--filter=blob:none"]];
    let mut reads = vec![Vec::new(); variants.len()];
    for unrelated in [40_000, 80_000, 160_000] {
        let dir = init("sha1")?;
        let root = dir.path();
        layered(root, unrelated, &[("main", 6, 2)])?;
        for (number, flags) in variants.iter().enumerate() {
            let (work, selected) = pack_range(root, &RANGE, flags, &format!("w12-store-{number}"))?;
            let case = format!("store={unrelated} {flags:?}");
            assert_eq!(work.pack_verifies, 0, "{case} {work:?}");
            assert_eq!(work.pack_verify_bytes, 0, "{case} {work:?}");
            if flags.contains(&"--filter=blob:none") {
                assert_eq!(work.odb_blob_reads, 0, "{case} {work:?}");
                assert_eq!(work.rev_list_blob_reads, 0, "{case} {work:?}");
            }
            reads_follow_selection(&work, selected, &case);
            reads[number].push(work.pack_record_reads);
        }
    }
    eprintln!("pack-objects record reads by store size (plain, offset, blobless): {reads:?}");
    for (flags, reads) in variants.iter().zip(&reads) {
        flat(reads, 0, &format!("record reads {flags:?}"));
    }
    Ok(())
}

/// The other two dimensions of the same range pack, above a fixed store:
/// the number of commits in the range, and the number of files each of them
/// rewrites.
///
/// Record reads grow with the selection and no faster. A blobless pack
/// reads no blob however many each commit changes, so its reads follow the
/// commits and trees alone.
///
/// Catches: re-reading a base once per delta made from it, walking the
/// range once per selected object, and a blobless walk that opens blobs to
/// skip them.
#[test]
fn small_range_pack_work_grows_with_the_selection_and_no_faster() -> Result {
    let variants: [&[&str]; 2] = [&[], &["--filter=blob:none"]];
    let dir = init("sha1")?;
    let root = dir.path();
    // One history for each range, so that every range stands on one root:
    // a delta whose base lies below the range is rebuilt from the whole
    // chain under it, which is another dimension, capped by the pack depth.
    let histories = [
        ("commits4", 5, 2),
        ("commits8", 9, 2),
        ("commits16", 17, 2),
        ("files2", 5, 2),
        ("files4", 5, 4),
        ("files8", 5, 8),
    ];
    layered(root, 40_000, &histories)?;
    let mut by_commits = [Vec::new(), Vec::new()];
    for commits in [4, 8, 16] {
        let range = [
            format!("commits{commits}"),
            format!("^commits{commits}~{commits}"),
        ];
        let range: Vec<&str> = range.iter().map(String::as_str).collect();
        for (number, flags) in variants.iter().enumerate() {
            let (work, selected) =
                pack_range(root, &range, flags, &format!("w12-commits-{number}"))?;
            let case = format!("commits={commits} {flags:?}");
            assert_eq!(work.pack_verifies, 0, "{case} {work:?}");
            reads_follow_selection(&work, selected, &case);
            by_commits[number].push((selected, work.pack_record_reads));
        }
    }
    eprintln!(
        "pack-objects (selected, record reads) by commits in range (plain, blobless): \
         {by_commits:?}"
    );
    // A file's versions are stored as a chain of deltas along the range.
    // Reads still follow the selection, not the selection times the chain.
    for rows in &by_commits {
        let reads: Vec<usize> = rows.iter().map(|row| row.1).collect();
        linear(&reads, 16, "record reads by commits in range");
    }

    let mut by_files = [Vec::new(), Vec::new()];
    for files in [2, 4, 8] {
        let range = [format!("files{files}"), format!("^files{files}~4")];
        let range: Vec<&str> = range.iter().map(String::as_str).collect();
        for (number, flags) in variants.iter().enumerate() {
            let (work, selected) = pack_range(root, &range, flags, &format!("w12-files-{number}"))?;
            let case = format!("files={files} {flags:?}");
            assert_eq!(work.pack_verifies, 0, "{case} {work:?}");
            if number == 1 {
                assert_eq!(work.odb_blob_reads, 0, "{case} {work:?}");
                assert_eq!(work.rev_list_blob_reads, 0, "{case} {work:?}");
            }
            reads_follow_selection(&work, selected, &case);
            by_files[number].push((selected, work.pack_record_reads));
        }
    }
    eprintln!(
        "pack-objects (selected, record reads) by files per commit (plain, blobless): \
         {by_files:?}"
    );
    // Four commits and their trees, whatever the blobs.
    let blobless: Vec<usize> = by_files[1].iter().map(|row| row.1).collect();
    flat(&blobless, 0, "blobless record reads by files");
    Ok(())
}

/// A selection that is no small part of the store takes the ordinary
/// copy, which hashes the packs it copies from. Each is hashed once,
/// however many of its records are copied.
///
/// Catches: one whole-pack hash per reused record, which multiplies the
/// selection by the pack, and a copy that skips the check.
#[test]
fn large_selection_hashes_each_source_pack_once() -> Result {
    let mut table = Vec::new();
    for commits in [8, 16, 32] {
        let dir = init("sha1")?;
        let root = dir.path();
        layered(root, 2, &[("main", commits, 2)])?;
        let sizes = pack_sizes(root)?;
        let (work, selected) = pack_range(
            root,
            &["main", "other"],
            &["--delta-base-offset"],
            "w12-dense",
        )?;
        // Both packs hold selected objects.
        assert_eq!(work.pack_verifies, sizes.len(), "{commits}: {work:?}");
        assert!(
            work.pack_verify_bytes as usize <= sizes.iter().sum(),
            "{commits}: {work:?} of {sizes:?}"
        );
        table.push((selected, work.pack_verifies, work.pack_verify_bytes));
    }
    eprintln!("pack-objects dense copy (selected, whole-pack checks, hashed bytes): {table:?}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1123, PWR-1124, PWR-1126: walks above a commit-graph
// ---------------------------------------------------------------------

fn commit(stream: &mut String, branch: &str, mark: usize, parents: &[usize]) -> Result {
    let message = mark.to_string();
    writeln!(
        stream,
        "commit refs/heads/{branch}\nmark :{mark}\ncommitter A <a@a> {} +0000\ndata {}\n{message}",
        1_700_000_000 + mark,
        message.len()
    )?;
    for (nth, parent) in parents.iter().enumerate() {
        let edge = if nth == 0 { "from" } else { "merge" };
        writeln!(stream, "{edge} :{parent}")?;
    }
    writeln!(stream)?;
    Ok(())
}

/// A stem, `width` branches of `length` commits from its tip, and two
/// tips, `left` and `right`, that each merge every branch, in opposite
/// orders. Every branch tip is a merge base of the two.
///
/// The branches grow level by level, so that commit dates follow depth as
/// they do in a history written over time. Written one branch after the
/// other, every commit of a later branch would be newer than the tip of an
/// earlier one, and a walk in date order, C Git's included, would have to
/// pass the whole of each branch to reach the next base.
fn braid(root: &Path, width: usize, length: usize) -> Result {
    let mut stream = String::new();
    let mut mark = 0;
    let mut next = |stream: &mut String, branch: &str, parents: &[usize]| -> Result<usize> {
        mark += 1;
        commit(stream, branch, mark, parents)?;
        Ok(mark)
    };
    let mut stem = next(&mut stream, "stem", &[])?;
    for _ in 0..7 {
        stem = next(&mut stream, "stem", &[stem])?;
    }
    let mut tips = vec![stem; width];
    for _ in 0..length {
        for (branch, tip) in tips.iter_mut().enumerate() {
            *tip = next(&mut stream, &format!("b{branch}"), &[*tip])?;
        }
    }
    for (side, order) in [
        ("left", tips.clone()),
        ("right", tips.iter().rev().copied().collect::<Vec<_>>()),
    ] {
        let mut tip = order[0];
        for &other in &order[1..] {
            tip = next(&mut stream, side, &[tip, other])?;
        }
    }
    import(root, &stream)?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(())
}

/// `merge-base --all` of two tips that share `width` bases, each above
/// `length` commits of its own branch.
///
/// The rows visited and the commits read grow with the width and no faster,
/// and not at all with the length of the branches below the bases.
///
/// Catches: one ancestry walk per candidate pair when redundant bases are
/// removed (quadratic in width), descending below the bases (work that
/// follows width times length), and reading the object of every passed row.
#[test]
fn merge_base_work_follows_the_width_of_the_dag_not_its_area() -> Result {
    for hash in ["sha1", "sha256"] {
        let probe = |width: usize, length: usize| -> Result<(usize, usize)> {
            let dir = init(hash)?;
            let root = dir.path();
            braid(root, width, length)?;
            let args = ["merge-base", "--all", "left", "right"];
            let expected = git(root, &args)?.stdout;
            let (actual, work) = ok(root, &args, b"");
            assert_eq!(actual, expected, "{hash} width={width} length={length}");
            assert_eq!(sorted_lines(&actual).len() - 1, width);
            let (one, _) = ok(root, &["merge-base", "left", "right"], b"");
            assert_eq!(one, git(root, &["merge-base", "left", "right"])?.stdout);
            Ok((work.graph_visited_nodes, work.odb_commit_reads))
        };
        let by_width = [probe(8, 30)?, probe(16, 30)?, probe(32, 30)?];
        let by_length = [probe(8, 30)?, probe(8, 60)?, probe(8, 120)?];
        eprintln!(
            "{hash} merge-base (rows, commit reads) by width {by_width:?}, by length {by_length:?}"
        );
        let rows: Vec<usize> = by_width.iter().map(|work| work.0).collect();
        let reads: Vec<usize> = by_width.iter().map(|work| work.1).collect();
        linear(&rows, 16, "rows by width");
        linear(&reads, 8, "commit reads by width");
        // The merges, the bases and a parent of each: never the branches.
        assert!(rows[2] <= 4 * 32, "{hash}: {rows:?}");
        assert!(reads[2] <= 8, "{hash}: {reads:?}");
        let rows: Vec<usize> = by_length.iter().map(|work| work.0).collect();
        let reads: Vec<usize> = by_length.iter().map(|work| work.1).collect();
        flat(&rows, 0, "rows by branch length");
        flat(&reads, 0, "commit reads by branch length");
    }
    Ok(())
}

/// A shared stem of `stem` commits under two branches of `length` each.
fn forked(root: &Path, stem: usize, length: usize) -> Result {
    let mut stream = String::new();
    for mark in 1..=stem {
        let parents = if mark == 1 { vec![] } else { vec![mark - 1] };
        commit(&mut stream, "main", mark, &parents)?;
    }
    for (side, branch) in ["main", "side"].into_iter().enumerate() {
        for nth in 1..=length {
            let mark = stem + side * length + nth;
            let parent = if nth == 1 { stem } else { mark - 1 };
            commit(&mut stream, branch, mark, &[parent])?;
        }
    }
    import(root, &stream)?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(())
}

/// `rev-list --count --left-right` of a symmetric range, a topological
/// listing of its newest commits and a ranged log, above a growing stem
/// and then along growing branches.
///
/// The excluded history costs nothing: rows and commit reads are the same
/// above 200, 400 or 800 shared commits. Along the branches the rows grow
/// with the range and no faster, and the count reads no more commits.
///
/// Catches: painting or loading the excluded history, a commit read per
/// passed row, and a listing that sorts the whole history to print a few.
#[test]
fn range_walk_work_follows_the_range_not_the_history_below_it() -> Result {
    let queries: [&[&str]; 3] = [
        &["rev-list", "--count", "--left-right", "main...side"],
        &["rev-list", "--topo-order", "-n", "10", "main", "^side"],
        &["log", "--format=%H", "-n", "10", "side..main"],
    ];
    let probe = |stem: usize, length: usize| -> Result<Vec<(usize, usize)>> {
        let dir = init("sha1")?;
        let root = dir.path();
        forked(root, stem, length)?;
        let mut spent = Vec::new();
        for args in queries {
            let expected = git(root, args)?.stdout;
            let (actual, work) = ok(root, args, b"");
            assert_eq!(actual, expected, "stem={stem} length={length} {args:?}");
            spent.push((work.graph_visited_nodes, work.odb_commit_reads));
        }
        Ok(spent)
    };
    let by_stem = [probe(200, 40)?, probe(400, 40)?, probe(800, 40)?];
    let by_length = [probe(200, 40)?, probe(200, 80)?, probe(200, 160)?];
    eprintln!("range walks (rows, commit reads) per query by stem {by_stem:?}");
    eprintln!("range walks (rows, commit reads) per query by length {by_length:?}");
    for query in 0..queries.len() {
        let rows: Vec<usize> = by_stem.iter().map(|work| work[query].0).collect();
        let reads: Vec<usize> = by_stem.iter().map(|work| work[query].1).collect();
        flat(&rows, 0, &format!("rows by stem {:?}", queries[query]));
        flat(
            &reads,
            0,
            &format!("commit reads by stem {:?}", queries[query]),
        );
        let rows: Vec<usize> = by_length.iter().map(|work| work[query].0).collect();
        let reads: Vec<usize> = by_length.iter().map(|work| work[query].1).collect();
        linear(&rows, 16, &format!("rows by length {:?}", queries[query]));
        // The count names no commit, and the listings name ten.
        flat(
            &reads,
            0,
            &format!("commit reads by length {:?}", queries[query]),
        );
        assert!(reads[2] <= 32, "{:?}: {reads:?}", queries[query]);
    }
    Ok(())
}

/// `log --simplify-by-decoration` over a whole history, with more tags and
/// then with more commits between them.
///
/// It reads the commits it shows: reads grow with the decorations and no
/// faster, and stay the same when the history between them grows fourfold.
/// Rows grow with the history, once.
///
/// Catches: reading every passed commit to test for a decoration, and
/// restarting the walk at each decoration (decorations times history).
#[test]
fn decoration_walk_reads_follow_the_decorations_and_rows_the_history() -> Result {
    for hash in ["sha1", "sha256"] {
        let probe = |length: usize, tags: usize| -> Result<(usize, usize)> {
            let dir = init(hash)?;
            let root = dir.path();
            // A root with a file, as a history has. The others change nothing.
            let mut stream = String::from(
                "commit refs/heads/main\nmark :1\ncommitter A <a@a> 1700000001 +0000\n\
                 data 1\n1\nM 100644 inline f\ndata 2\nx\n\n",
            );
            for mark in 2..=length {
                commit(&mut stream, "main", mark, &[mark - 1])?;
                // Evenly spread, and never the tip or the root.
                if mark % (length / (tags + 1)) == 0 && mark < length {
                    writeln!(stream, "reset refs/tags/t{mark}\nfrom :{mark}\n")?;
                }
            }
            import(root, &stream)?;
            git(root, &["commit-graph", "write", "--reachable"])?;
            let args = ["log", "--simplify-by-decoration", "--format=%H", "main"];
            let expected = git(root, &args)?.stdout;
            let (actual, work) = ok(root, &args, b"");
            assert_eq!(actual, expected, "{hash} length={length} tags={tags}");
            // The tags, the tip and the root.
            assert_eq!(sorted_lines(&actual).len() - 1, tags + 2);
            Ok((work.graph_visited_nodes, work.odb_commit_reads))
        };
        let by_tags = [probe(660, 10)?, probe(660, 21)?, probe(660, 43)?];
        let by_length = [probe(330, 10)?, probe(660, 10)?, probe(1320, 10)?];
        eprintln!(
            "{hash} decoration walk (rows, commit reads) by tags {by_tags:?}, by length {by_length:?}"
        );
        let reads: Vec<usize> = by_tags.iter().map(|work| work.1).collect();
        linear(&reads, 16, "commit reads by decorations");
        assert!(reads[2] <= 3 * 43 + 16, "{hash}: {reads:?}");
        let rows: Vec<usize> = by_tags.iter().map(|work| work.0).collect();
        flat(&rows, 8, "rows by decorations");
        let reads: Vec<usize> = by_length.iter().map(|work| work.1).collect();
        flat(&reads, 0, "commit reads by history");
        let rows: Vec<usize> = by_length.iter().map(|work| work.0).collect();
        linear(&rows, 16, "rows by history");
        assert!(rows[2] <= 2 * 1320 + 16, "{hash}: {rows:?}");
    }
    Ok(())
}

/// Found by the probe above, whose first fixture had commits without files:
/// C Git shows a root under `--simplify-by-decoration` when its tree is not
/// empty, and only then, whether or not a ref names it. rgit showed every
/// root. A merge that joins a root which is not shown is not shown either.
#[test]
fn decoration_walk_shows_a_root_for_its_tree_and_not_for_its_refs() -> Result {
    let empty =
        |root: &Path, message: &str| git(root, &["commit", "-q", "--allow-empty", "-m", message]);
    let with_file = |root: &Path, name: &str, message: &str| -> Result {
        fs::write(root.join(name), message)?;
        git(root, &["add", name])?;
        git(root, &["commit", "-qm", message])?;
        Ok(())
    };
    type Fixture<'a> = (&'a str, &'a dyn Fn(&Path) -> Result);
    let fixtures: [Fixture; 5] = [
        ("empty root", &|root| {
            for message in ["1", "2", "3"] {
                empty(root, message)?;
            }
            git(root, &["tag", "middle", "HEAD~1"])?;
            Ok(())
        }),
        ("empty root with a tag", &|root| {
            empty(root, "1")?;
            git(root, &["tag", "root"])?;
            empty(root, "2")?;
            empty(root, "3")?;
            Ok(())
        }),
        ("root with a file", &|root| {
            with_file(root, "f", "1")?;
            empty(root, "2")?;
            empty(root, "3")?;
            Ok(())
        }),
        ("empty root, then a file", &|root| {
            empty(root, "1")?;
            with_file(root, "f", "2")?;
            git(root, &["tag", "file"])?;
            empty(root, "3")?;
            Ok(())
        }),
        ("merge of a tagged empty root", &|root| {
            with_file(root, "f", "1")?;
            git(root, &["checkout", "-q", "--orphan", "other"])?;
            git(root, &["rm", "-qrf", "."])?;
            empty(root, "o1")?;
            git(root, &["tag", "other-root"])?;
            git(root, &["checkout", "-q", "main"])?;
            let merge = [
                "merge",
                "-q",
                "--allow-unrelated-histories",
                "-m",
                "m",
                "other",
            ];
            git(root, &merge)?;
            empty(root, "4")?;
            Ok(())
        }),
    ];
    let queries: [&[&str]; 6] = [
        &["log", "--simplify-by-decoration", "--format=%s", "main"],
        &[
            "log",
            "--simplify-by-decoration",
            "--format=%s %p",
            "--parents",
            "--all",
        ],
        &[
            "log",
            "--simplify-by-decoration",
            "--format=%s",
            "--graph",
            "main",
        ],
        &[
            "log",
            "--simplify-by-decoration",
            "--format=%s",
            "--topo-order",
            "--all",
        ],
        &["rev-list", "--simplify-by-decoration", "--count", "main"],
        &["rev-list", "--simplify-by-decoration", "--parents", "--all"],
    ];
    for hash in ["sha1", "sha256"] {
        for (name, build) in fixtures {
            let dir = init(hash)?;
            let root = dir.path();
            build(root)?;
            for graph in [false, true] {
                if graph {
                    git(root, &["commit-graph", "write", "--reachable"])?;
                }
                for args in queries {
                    let expected = git(root, args)?.stdout;
                    let (actual, _) = ok(root, args, b"");
                    assert_eq!(
                        String::from_utf8_lossy(&actual),
                        String::from_utf8_lossy(&expected),
                        "{hash} {name} graph={graph} {args:?}"
                    );
                }
            }
        }
    }
    Ok(())
}
