//! Wave 19 Lane 3 regression, scaling, and C Git parity tests:
//! - PWR-1232: Zero-ODB `tag --sort=-v:refname` with prefix-bounded packed-refs scaling
//! - PWR-1234: Zero-ODB `branch -a` isolated from packed tags + indexed reftable point-lookup scaling
//! - PWR-1235 Part 2: Multi-pack MIDX+bitmap C Git reuse & 8/16/32-pack scaling
//! - PWR-1235 Part 3: Commit-graph Bloom v1/v2 byte-for-byte parity on non-ASCII UTF-8 paths

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use rgit_core::{
    BranchSelection, Repository,
    maintenance::{CommitGraphOptions, pack_plumbing::MidxWriteOptions},
    ref_format::{Format, RefQuery, RefSource, SortKey},
    reftable::take_record_visits,
    store::{self, hotpath_counters, reset_hotpath_counters},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "W19 Test")
        .env("GIT_AUTHOR_EMAIL", "w19@example.invalid")
        .env("GIT_COMMITTER_NAME", "W19 Test")
        .env("GIT_COMMITTER_EMAIL", "w19@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed ({:?}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out)
}

fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "W19 Test")
        .env("GIT_AUTHOR_EMAIL", "w19@example.invalid")
        .env("GIT_COMMITTER_NAME", "W19 Test")
        .env("GIT_COMMITTER_EMAIL", "w19@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed ({:?}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out)
}

fn fast_import_pack(
    root: &Path,
    branch: &str,
    base_seq: usize,
    count: usize,
    from: Option<&str>,
) -> Result {
    let mut script = Vec::new();
    let base_ts = 1_700_000_000usize;
    for i in 0..count {
        let seq = base_seq + i;
        writeln!(script, "commit {branch}")?;
        writeln!(
            script,
            "committer W19 <w19@example.invalid> {} +0000",
            base_ts + seq * 60
        )?;
        let msg = format!("commit {seq}\n");
        writeln!(script, "data {}\n{msg}", msg.len())?;
        if i == 0
            && let Some(parent) = from
        {
            writeln!(script, "from {parent}")?;
        }
        let body = format!("payload {seq}\n").repeat(4);
        writeln!(
            script,
            "M 100644 inline d{}/f{}.txt\ndata {}\n{body}",
            seq % 8,
            seq % 16,
            body.len()
        )?;
    }
    writeln!(script, "done")?;
    git_stdin(root, &["fast-import", "--quiet"], &script)?;
    git(root, &["repack", "-dq"])?;
    Ok(())
}

#[test]
fn w19_p3_tag_version_sort_zero_odb_and_linear_scaling() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut packed_bytes = Vec::new();
        for n_tags in [200usize, 400, 800] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;

            // Create 1 commit + n_tags annotated tags + 400 unrelated remote refs.
            let mut stream = Vec::new();
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(stream, "mark :1")?;
            writeln!(
                stream,
                "committer W19 <w19@example.invalid> 1700000000 +0000"
            )?;
            writeln!(stream, "data 5\ninit\n")?;
            writeln!(stream, "M 100644 inline a.txt\ndata 2\na\n")?;
            for i in 0..n_tags {
                let name = format!("v{}.{}.{}", i / 50, (i / 5) % 10, i % 5);
                writeln!(stream, "tag {name}")?;
                writeln!(stream, "from :1")?;
                writeln!(
                    stream,
                    "tagger W19 <w19@example.invalid> {} +0000",
                    1_700_000_000 + i
                )?;
                let msg = format!("release {name}\n");
                writeln!(stream, "data {}\n{msg}", msg.len())?;
            }
            writeln!(stream, "done")?;
            git_stdin(root, &["fast-import", "--quiet"], &stream)?;

            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            let head = head.trim();
            let mut ref_updates = String::new();
            for i in 0..400 {
                ref_updates.push_str(&format!("create refs/remotes/origin/b_{i:04} {head}\n"));
            }
            git_stdin(root, &["update-ref", "--stdin"], ref_updates.as_bytes())?;
            git(root, &["repack", "-adq"])?;
            git(root, &["pack-refs", "--all"])?;

            let expected = git(root, &["tag", "--sort=-v:refname"])?.stdout;

            let repo = Repository::discover_history(root)?;
            let format = Format::parse("%(refname:strip=2)")?;
            let sort = [SortKey::parse("-v:refname")?];
            reset_hotpath_counters();
            let rows = repo.ref_rows_with_warnings(
                &RefQuery {
                    source: RefSource::Tags,
                    patterns: &[],
                    include_root: false,
                    exclude: &[],
                    start_after: None,
                    quote: None,
                    merged: &[],
                    no_merged: &[],
                    contains: &[],
                    no_contains: &[],
                    points_at: &[],
                    ignore_case: false,
                    sort: &sort,
                    count: None,
                    format: &format,
                    config_directory: Some(root),
                    config_overrides: &[],
                },
                &mut Vec::new(),
            )?;
            let work = hotpath_counters();
            assert_eq!(rows.as_lines(), expected.as_slice(), "{hash}/{n_tags}");
            // Zero ODB / pack / header / object reads for pure refname version sort!
            assert_eq!(work.pack_catalog_opens, 0, "{hash}/{n_tags}: {work:?}");
            assert_eq!(work.pack_record_reads, 0, "{hash}/{n_tags}: {work:?}");
            assert_eq!(work.header_lookups, 0, "{hash}/{n_tags}: {work:?}");
            assert_eq!(work.object_reads, 0, "{hash}/{n_tags}: {work:?}");
            packed_bytes.push(work.packed_refs_bytes);
        }
        // Linear scaling of packed-refs read bytes across n -> 2n -> 4n.
        assert!(
            packed_bytes[2] <= packed_bytes[0] * 4 + 32_768,
            "{hash}: superlinear packed-refs bytes: {packed_bytes:?}"
        );
    }
    Ok(())
}

#[test]
fn w19_branch_a_zero_odb_and_tag_isolation() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        fast_import_pack(root, "refs/heads/main", 0, 3, None)?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let head = head.trim();

        let mut updates = String::new();
        updates.push_str(&format!("create refs/heads/topic {head}\n"));
        updates.push_str(&format!("create refs/remotes/origin/main {head}\n"));
        updates.push_str(&format!("create refs/remotes/origin/dev {head}\n"));
        for i in 0..1_200 {
            updates.push_str(&format!("create refs/tags/v{i:05} {head}\n"));
        }
        git_stdin(root, &["update-ref", "--stdin"], updates.as_bytes())?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )?;
        git(root, &["pack-refs", "--all"])?;
        let packed_len = fs::metadata(root.join(".git/packed-refs"))?.len() as usize;

        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let rows = repo.list_branches(&BranchSelection {
            locals: true,
            remotes: true,
            ..BranchSelection::default()
        })?;
        let work = hotpath_counters();

        assert_eq!(work.pack_catalog_opens, 0, "{hash}: {work:?}");
        assert_eq!(work.pack_record_reads, 0, "{hash}: {work:?}");
        assert_eq!(work.object_reads, 0, "{hash}: {work:?}");
        // Prefix-bounded packed-refs scan must not read the entire 1,200-tag file.
        assert!(
            work.packed_refs_bytes < packed_len,
            "{hash}: read {} bytes vs packed-refs {} bytes",
            work.packed_refs_bytes,
            packed_len
        );
        let names: Vec<String> = rows
            .iter()
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "main",
                "topic",
                "remotes/origin/HEAD",
                "remotes/origin/dev",
                "remotes/origin/main",
            ],
            "{hash}"
        );
        assert!(rows[0].current);
        assert_eq!(rows[2].symbolic.as_deref(), Some(b"origin/main".as_slice()));
    }
    Ok(())
}

#[test]
fn w19_reftable_indexed_point_lookup_scaling() -> Result {
    let mut point_visits = Vec::new();
    for n_refs in [1_000usize, 2_000, 4_000] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--ref-format=reftable"])?;
        fast_import_pack(root, "refs/heads/main", 0, 2, None)?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let head = head.trim();

        let mut updates = String::new();
        for i in 0..n_refs {
            updates.push_str(&format!("create refs/heads/b_{i:05} {head}\n"));
        }
        git_stdin(root, &["update-ref", "--stdin"], updates.as_bytes())?;
        git(root, &["pack-refs", "--all"])?;

        let repo = Repository::discover_history(root)?;
        let _ = take_record_visits();
        assert!(!repo.reference_exists(b"refs/replace/deadbeef")?);
        assert!(repo.reference_exists(b"refs/heads/b_00500")?);
        let visits = take_record_visits();
        point_visits.push(visits);
        assert!(
            visits <= 128,
            "n={n_refs}: indexed reftable point lookup visited {visits} records"
        );
    }
    // O(log n) / O(1) visits across 1k -> 2k -> 4k refs (no linear scan).
    assert!(
        point_visits[2] <= point_visits[0] * 2 + 32,
        "point lookup visits grew super-logarithmically: {point_visits:?}"
    );
    Ok(())
}

#[test]
fn w19_p6_midx_write_bitmap_cgit_reuse_and_scaling() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut reuse_verifies = Vec::new();
        for n_packs in [8usize, 16, 32] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            git(root, &["config", "gc.auto", "0"])?;
            git(root, &["config", "maintenance.auto", "false"])?;

            let cpp = 6;
            for p in 0..n_packs {
                let from = (p > 0).then_some("refs/heads/main^0");
                fast_import_pack(root, "refs/heads/main", p * cpp, cpp, from)?;
            }
            // Write MIDX + bitmap using C Git (which uses whole-second mtime tie-break).
            git(root, &["multi-pack-index", "write", "--bitmap"])?;
            let midx_path = root.join(".git/objects/pack/multi-pack-index");
            let before_bytes = fs::read(&midx_path)?;

            let repo = Repository::discover_history(root)?;
            store::reset_hotpath_counters();
            let wrote = repo.write_multi_pack_index_with(&MidxWriteOptions {
                bitmap: true,
                ..Default::default()
            })?;
            assert!(wrote, "{hash}/{n_packs}");
            let work = store::hotpath_counters();
            assert_eq!(
                work.pack_record_reads, 0,
                "{hash}/{n_packs}: C Git MIDX+bitmap should be reused without inflating records: {work:?}"
            );
            assert_eq!(
                work.pack_verifies, n_packs,
                "{hash}/{n_packs}: reuse must still verify every pack checksum: {work:?}"
            );
            assert_eq!(fs::read(&midx_path)?, before_bytes, "{hash}/{n_packs}");
            reuse_verifies.push(work.pack_verifies);

            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        }
        assert_eq!(reuse_verifies, vec![8, 16, 32], "{hash}");
    }
    Ok(())
}

#[test]
fn w19_commit_graph_bloom_v1_v2_byte_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;

        // Build commits exercising pure ASCII, multi-byte UTF-8 dirs & files (high bit >= 0x80
        // across both 4-byte blocks and tail bytes), UTF-8 BOM filenames, and deletions.
        let mut stream = Vec::new();
        stream.extend_from_slice(
            b"commit refs/heads/main\ncommitter W19 <w19@example.invalid> 1700000000 +0000\ndata 4\nc1\n\nM 100644 inline ascii.txt\ndata 2\na\n",
        );
        stream.extend_from_slice(
            b"commit refs/heads/main\ncommitter W19 <w19@example.invalid> 1700000060 +0000\ndata 4\nc2\n\nM 100644 inline \"src/\xc3\xbcm laut\xe6\xb1\x89\xe8\xaf\xad/\xe6\xb1\x89\xe8\xaf\xad.txt\"\ndata 3\nhi\nM 100644 inline \"\xef\xbb\xbfc.txt\"\ndata 4\nbom\n",
        );
        stream.extend_from_slice(
            b"commit refs/heads/main\ncommitter W19 <w19@example.invalid> 1700000120 +0000\ndata 4\nc3\n\nD \"\xef\xbb\xbfc.txt\"\nM 100644 inline ascii.txt\ndata 3\na2\n",
        );
        stream.extend_from_slice(b"done\n");
        git_stdin(root, &["fast-import", "--quiet"], &stream)?;

        let cg_path = root.join(".git/objects/info/commit-graph");
        let write_opts = CommitGraphOptions {
            changed_paths: true,
            ..CommitGraphOptions::default()
        };

        // 1. Default (unset config, no prior graph) -> Bloom v1 byte-for-byte identical to C Git!
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let git_v1 = fs::read(&cg_path)?;
        fs::remove_file(&cg_path)?;
        let repo = Repository::discover_history(root)?;
        repo.write_commit_graph_with(&write_opts)?;
        let rgit_v1 = fs::read(&cg_path)?;
        assert_eq!(
            rgit_v1, git_v1,
            "{hash}: default v1 commit-graph bytes differ"
        );
        git(root, &["commit-graph", "verify"])?;

        // 2. Explicit commitGraph.changedPathsVersion=2 -> Bloom v2 byte-for-byte identical to C Git!
        fs::remove_file(&cg_path)?;
        git(
            root,
            &[
                "-c",
                "commitGraph.changedPathsVersion=2",
                "commit-graph",
                "write",
                "--reachable",
                "--changed-paths",
            ],
        )?;
        let git_v2 = fs::read(&cg_path)?;
        assert_ne!(
            git_v1, git_v2,
            "{hash}: UTF-8 fixture must distinguish v1 and v2"
        );
        fs::remove_file(&cg_path)?;
        repo.write_commit_graph_with_config(&write_opts, Some(b"2"))?;
        let rgit_v2 = fs::read(&cg_path)?;
        assert_eq!(
            rgit_v2, git_v2,
            "{hash}: explicit v2 commit-graph bytes differ"
        );
        git(root, &["commit-graph", "verify"])?;

        // 3. Default (-1) with existing v2 graph -> preserves v2 byte-for-byte!
        repo.write_commit_graph_with_config(&write_opts, Some(b"-1"))?;
        assert_eq!(fs::read(&cg_path)?, git_v2, "{hash}: -1 must preserve v2");

        // 4. Explicit 1 over existing v2 graph -> writes v1 byte-for-byte!
        repo.write_commit_graph_with_config(&write_opts, Some(b"1"))?;
        assert_eq!(
            fs::read(&cg_path)?,
            git_v1,
            "{hash}: explicit 1 must overwrite v2"
        );

        // 5. Unsupported version fails closed explicitly.
        assert!(
            repo.write_commit_graph_with_config(&write_opts, Some(b"3"))
                .is_err()
        );
    }
    Ok(())
}
