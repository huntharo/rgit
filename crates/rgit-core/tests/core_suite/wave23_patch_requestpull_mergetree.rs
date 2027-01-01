//! Wave 23 Lane 2 deterministic work-count, scaling, and dual-hash (SHA-1 &
//! SHA-256) Git-parity regression tests for:
//! - `PWR-1311`: `patch-id` `0x0C`/`0x0B` whitespace parity & 128 KiB streaming I/O
//! - `PWR-1312`: non-linear `format-patch` (skipping merges in Git order, empty/binary, `--base`)
//! - `PWR-1314`: `merge-tree -X <option>` (`rename-threshold`, `ours`, `theirs`, space, diff-algorithm)

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, ObjectId, Repository, measure_status_perf,
    patch_id::{self, Mode},
    store::HashKind,
};
use std::{
    io::{self, BufRead, Read, Write},
    path::Path,
    process::Stdio,
};

fn run_fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    let status = child.wait()?;
    assert!(status.success(), "fast-import failed: {status}");
    Ok(())
}

fn git_stdout_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let out = std::thread::scope(|scope| -> Result<std::process::Output> {
        let writer = scope.spawn(move || -> io::Result<()> {
            stdin.write_all(stdin_bytes)?;
            drop(stdin);
            Ok(())
        });
        let out = child.wait_with_output()?;
        writer.join().map_err(|_| "stdin writer panicked")??;
        Ok(out)
    })?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_command(root).args(args).output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

struct CountingReader<'a> {
    data: &'a [u8],
    pos: usize,
    reads: usize,
    max_chunk: usize,
}

impl<'a> CountingReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            reads: 0,
            max_chunk: usize::MAX,
        }
    }

    fn with_chunk_limit(data: &'a [u8], max_chunk: usize) -> Self {
        Self {
            data,
            pos: 0,
            reads: 0,
            max_chunk,
        }
    }
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        let rem = &self.data[self.pos..];
        let n = rem.len().min(buf.len()).min(self.max_chunk);
        buf[..n].copy_from_slice(&rem[..n]);
        self.pos += n;
        Ok(n)
    }
}

impl BufRead for CountingReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.reads += 1;
        let rem = &self.data[self.pos..];
        let n = rem.len().min(self.max_chunk);
        Ok(&rem[..n])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.data.len());
    }
}

#[test]
fn wave23_patch_id_whitespace_byte_matrix_dual_hash_parity() -> Result {
    for (hash_name, hash_kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash_name])?;
        let width = hash_kind.byte_len() * 2;

        // Build a single stream exercising:
        // - lone form-feed lines (`-\x0c`, matching Linux `arch/ia64/kernel/unwind.c`)
        // - mid-line form-feed (`0x0C`) and vertical tab (`0x0B`)
        // - ASCII control bytes `0x01..=0x20` (excluding NUL and LF)
        let mut stream = Vec::new();
        for b in 1u8..=0x20 {
            if b == b'\n' {
                continue;
            }
            let oid = format!("{b:0width$x}");
            stream.extend_from_slice(b"commit ");
            stream.extend_from_slice(oid.as_bytes());
            stream.extend_from_slice(
                b"\ndiff --git a/arch/ia64/kernel/unwind.c b/arch/ia64/kernel/unwind.c\n\
                  index 1111111..2222222 100644\n\
                  --- a/arch/ia64/kernel/unwind.c\n\
                  +++ b/arch/ia64/kernel/unwind.c\n\
                  @@ -1,4 +1,2 @@\n\
                  -",
            );
            stream.push(b);
            stream.extend_from_slice(b"\n-alpha");
            stream.push(b);
            stream.extend_from_slice(b"beta\n-");
            stream.push(b);
            stream.extend_from_slice(b"\n-");
            stream.push(b);
            stream.extend_from_slice(b"\n+gamma\n+delta\n");
        }

        for (flag, mode) in [
            ("--stable", Mode::Stable),
            ("--unstable", Mode::Unstable),
            ("--verbatim", Mode::Verbatim),
        ] {
            let expected =
                String::from_utf8(git_stdout_with_stdin(root, &["patch-id", flag], &stream)?)?;
            let mut actual = String::new();
            patch_id::read(stream.as_slice(), hash_kind, mode, |entry| {
                actual.push_str(&format!("{} {}\n", entry.patch, entry.commit));
                Ok(())
            })?;
            assert_eq!(
                actual, expected,
                "{hash_name} {flag} byte-matrix parity mismatch"
            );
        }
    }
    Ok(())
}

#[test]
fn wave23_patch_id_streaming_read_calls_scale_linearly_by_chunk() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;

    let mut counts = Vec::new();
    for commits in [64usize, 128, 256] {
        let mut stream = Vec::new();
        for c in 0..commits {
            let oid = format!("{c:040x}");
            writeln!(
                stream,
                "commit {oid}\ndiff --git a/f{c}.c b/f{c}.c\nindex 1111111..2222222 100644\n--- a/f{c}.c\n+++ b/f{c}.c\n@@ -1,20 +1,20 @@"
            )?;
            for l in 0..20 {
                writeln!(stream, "-old line {c}/{l}\twith  spaces \x0c end")?;
                writeln!(stream, "+new line {c}/{l}\twith  spaces \x0c end")?;
            }
        }
        let expected = String::from_utf8(git_stdout_with_stdin(
            root,
            &["patch-id", "--stable"],
            &stream,
        )?)?;
        let mut reader = CountingReader::new(&stream);
        let mut actual = String::new();
        patch_id::read(&mut reader, HashKind::Sha1, Mode::Stable, |entry| {
            actual.push_str(&format!("{} {}\n", entry.patch, entry.commit));
            Ok(())
        })?;
        assert_eq!(actual, expected, "commits={commits} parity mismatch");
        // 128 KiB streaming reads: should perform ~ceil(bytes / 128 KiB) + 1 reads,
        // never per-line reads, and must actually record nonzero reads.
        let max_reads = stream.len().div_ceil(128 * 1024) * 2 + 4;
        assert!(
            reader.reads >= 1 && reader.reads <= max_reads,
            "commits={commits}: expected 1..={max_reads} chunked reads for {} bytes, got {}",
            stream.len(),
            reader.reads
        );
        counts.push((commits, reader.reads));
    }
    // Check 4n/n scaling stays <= 5x (strictly linear).
    assert!(
        counts[2].1 <= counts[0].1 * 5 + 4,
        "non-linear read scaling: {counts:?}"
    );

    // Fragmented 1-byte / 7-byte chunk reads on a 32 KiB hunk line must stay
    // linear (no O(n^2) rescanning from byte 0) and match Git byte-for-byte.
    let mut long_patch = Vec::new();
    let oid = format!("{:040x}", 0xabu32);
    writeln!(
        long_patch,
        "commit {oid}\ndiff --git a/big.txt b/big.txt\nindex 1111111..2222222 100644\n--- a/big.txt\n+++ b/big.txt\n@@ -1,1 +1,1 @@"
    )?;
    long_patch.push(b'-');
    long_patch.extend(std::iter::repeat_n(b'a', 32 * 1024));
    long_patch.push(b'\n');
    long_patch.push(b'+');
    long_patch.extend(std::iter::repeat_n(b'b', 32 * 1024));
    long_patch.push(b'\n');
    let expected_long = String::from_utf8(git_stdout_with_stdin(
        root,
        &["patch-id", "--stable"],
        &long_patch,
    )?)?;
    for chunk in [1usize, 7] {
        let mut reader = CountingReader::with_chunk_limit(&long_patch, chunk);
        let mut actual = String::new();
        patch_id::read(&mut reader, HashKind::Sha1, Mode::Stable, |entry| {
            actual.push_str(&format!("{} {}\n", entry.patch, entry.commit));
            Ok(())
        })?;
        assert_eq!(actual, expected_long, "chunk={chunk} long-line parity");
        assert!(reader.reads >= long_patch.len().div_ceil(chunk));
    }
    Ok(())
}

#[test]
fn wave23_format_patch_non_linear_dual_hash_and_scaling() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Build a non-linear DAG with merges, same-timestamp ties, an empty commit,
        // and a binary commit across 24 commits.
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase\n\
             M 100644 inline shared.txt\ndata 5\nbase\n"
        )?;
        // Prereq commit before range base
        writeln!(
            stream,
            "commit refs/heads/main\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 6\nprereq\nfrom :1\n\
             M 100644 inline prereq.txt\ndata 7\nprereq\n"
        )?;
        // Topic branch off :2
        writeln!(
            stream,
            "commit refs/heads/side\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\nside-1\nfrom :2\n\
             M 100644 inline s1.txt\ndata 3\ns1\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/side\nmark :4\ncommitter A <a@b.test> 1700000040 +0000\ndata 6\nside-2\nfrom :3\n\
             M 100644 inline s2.txt\ndata 3\ns2\n"
        )?;
        // Main branch off :2 with interleaved & tied timestamps
        writeln!(
            stream,
            "commit refs/heads/main\nmark :5\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\nmain-1\nfrom :2\n\
             M 100644 inline m1.txt\ndata 3\nm1\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :6\ncommitter A <a@b.test> 1700000050 +0000\ndata 10\nmerge-side\nfrom :5\nmerge :4\n\
             M 100644 inline s1.txt\ndata 3\ns1\n\
             M 100644 inline s2.txt\ndata 3\ns2\n"
        )?;
        // Empty commit after merge
        writeln!(
            stream,
            "commit refs/heads/main\nmark :7\ncommitter A <a@b.test> 1700000060 +0000\ndata 9\nempty-one\nfrom :6\n"
        )?;
        // Binary commit after empty
        writeln!(
            stream,
            "commit refs/heads/main\nmark :8\ncommitter A <a@b.test> 1700000070 +0000\ndata 7\nbin-one\nfrom :7\n\
             M 100644 inline data.bin\ndata 6\n\x00\x01\x02\x03\x04\x05"
        )?;
        // Second topic branch and second merge
        writeln!(
            stream,
            "commit refs/heads/side2\nmark :9\ncommitter A <a@b.test> 1700000080 +0000\ndata 7\nside2-1\nfrom :6\n\
             M 100644 inline s3.txt\ndata 3\ns3\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :10\ncommitter A <a@b.test> 1700000090 +0000\ndata 11\nmerge-side2\nfrom :8\nmerge :9\n\
             M 100644 inline s3.txt\ndata 3\ns3\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :11\ncommitter A <a@b.test> 1700000100 +0000\ndata 9\nfinal-one\nfrom :10\n\
             M 100644 inline final.txt\ndata 6\nfinal\n"
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["tag", "range-base", "main~4"])?;
        let base_oid = git_stdout(root, &["rev-parse", "range-base"])?;
        let base_oid = base_oid.trim();

        let expected_ids: Vec<String> = git_stdout(
            root,
            &[
                "rev-list",
                "--no-merges",
                "--reverse",
                &format!("{base_oid}..main"),
            ],
        )?
        .lines()
        .map(str::to_owned)
        .collect();

        let repo = Repository::discover_scripting(root)?;
        let range = format!("{base_oid}..main");
        let patches = repo.format_patches(Some(BStr::new(range.as_bytes())), None)?;
        let actual_ids: Vec<String> = patches.iter().map(|p| p.id.to_string()).collect();
        assert_eq!(actual_ids, expected_ids, "{hash} non-linear commit order");
        assert!(
            patches
                .iter()
                .any(|p| p.stats.is_empty() && p.patch.is_empty()),
            "{hash} expected empty commit patch"
        );
        assert!(
            patches
                .iter()
                .any(|p| p.patch.windows(16).any(|w| w == b"GIT binary patch")),
            "{hash} expected binary patch"
        );

        // Non-linear --base prerequisite walk (root -> merge -> final)
        let root_oid = git_stdout(root, &["rev-list", "--max-parents=0", "main"])?;
        let root_oid = root_oid.trim();
        let merge_parent = repo.resolve(BStr::new(b"main^"))?;
        let (resolved_base, prereqs) =
            repo.series_base(BStr::new(root_oid.as_bytes()), Some(merge_parent))?;
        assert_eq!(resolved_base.to_string(), root_oid);
        assert!(!prereqs.is_empty(), "{hash} expected non-linear prereqs");
    }

    // Scaling test: tree_reads must stay O(n) with commit count and O(1) with
    // untouched subtree width on a non-linear DAG with merges.
    let mut wide_reads = None;
    for width in [32usize, 128, 256] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "--bare", "-b", "main"])?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase"
        )?;
        for i in 0..width {
            writeln!(stream, "M 100644 inline static/d{i}/f.txt\ndata 4\n{i:04}")?;
        }
        writeln!(stream, "M 100644 inline hot.txt\ndata 2\n0\n")?;
        writeln!(
            stream,
            "commit refs/heads/side\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 4\nside\nfrom :1\n\
             M 100644 inline side.txt\ndata 2\ns\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 2\nm1\nfrom :1\n\
             M 100644 inline hot.txt\ndata 2\n1\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :4\ncommitter A <a@b.test> 1700000030 +0000\ndata 5\nmerge\nfrom :3\nmerge :2\n\
             M 100644 inline side.txt\ndata 2\ns\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :5\ncommitter A <a@b.test> 1700000040 +0000\ndata 2\nm2\nfrom :4\n\
             M 100644 inline hot.txt\ndata 2\n2\n"
        )?;
        run_fast_import(root, &stream)?;
        let repo = Repository::discover_scripting(root)?;
        let base = repo.resolve(BStr::new(b"main~2^"))?;
        let range = format!("{base}..main");
        let (patches, work) =
            measure_status_perf(|| repo.format_patches(Some(BStr::new(range.as_bytes())), None));
        let patches = patches?;
        assert_eq!(patches.len(), 3, "width={width}");
        let expected = *wide_reads.get_or_insert(work.tree_reads);
        assert_eq!(
            work.tree_reads, expected,
            "format-patch tree_reads must be O(1) in untouched width (width={width})"
        );
    }
    Ok(())
}

#[test]
fn wave23_merge_tree_strategy_options_dual_hash_and_scaling() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // 1. Rename threshold test (~38% similar file renamed on side A, edited on side B):
        // With default 50% threshold it's modify/delete conflict; with -X rename-threshold=30
        // it detects the rename and merges cleanly!
        let mut base_lines = String::new();
        for i in 0..20 {
            base_lines.push_str(&format!("shared_line_{i:02}_unchanged_content\n"));
        }
        let mut renamed_lines = String::new();
        for i in 0..8 {
            renamed_lines.push_str(&format!("shared_line_{i:02}_unchanged_content\n"));
        }
        for i in 8..20 {
            renamed_lines.push_str(&format!("completely_rewritten_block_{i:02}_xyz\n"));
        }
        let mut modified_lines = base_lines.clone();
        modified_lines.push_str("side_b_appended_line\n");

        let c_base = "line1\norig\nline3\n";
        let c_ours = "line1\nOURS\nline3\n";
        let c_theirs = "line1\nTHEIRS\nline3\n";
        let ws_base = "a  b\nc  d\ne\n";
        let ws_ours = "a    b\nc  d\ne\n";
        let ws_theirs = "a  b\nC  D\ne\n";

        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase\n\
             M 100644 inline old_name.c\ndata {}\n{base_lines}\
             M 100644 inline conflict.txt\ndata {}\n{c_base}\
             M 100644 inline ws.txt\ndata {}\n{ws_base}",
            base_lines.len(),
            c_base.len(),
            ws_base.len()
        )?;
        // Branch A (ours): renames old_name.c -> new_name.c with ~40% similarity,
        // edits conflict.txt, and changes whitespace in ws.txt.
        writeln!(
            stream,
            "commit refs/heads/ours\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 4\nours\nfrom :1\n\
             D old_name.c\n\
             M 100644 inline new_name.c\ndata {}\n{renamed_lines}\
             M 100644 inline conflict.txt\ndata {}\n{c_ours}\
             M 100644 inline ws.txt\ndata {}\n{ws_ours}",
            renamed_lines.len(),
            c_ours.len(),
            ws_ours.len()
        )?;
        // Branch B (theirs): edits old_name.c, edits conflict.txt differently,
        // edits ws.txt on same line with different text.
        writeln!(
            stream,
            "commit refs/heads/theirs\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\ntheirs\nfrom :1\n\
             M 100644 inline old_name.c\ndata {}\n{modified_lines}\
             M 100644 inline conflict.txt\ndata {}\n{c_theirs}\
             M 100644 inline ws.txt\ndata {}\n{ws_theirs}",
            modified_lines.len(),
            c_theirs.len(),
            ws_theirs.len()
        )?;
        run_fast_import(root, &stream)?;

        let repo = Repository::discover_scripting(root)?;
        for opts in [
            &[b"rename-threshold=30".as_slice()][..],
            &[b"rename-threshold=30", b"ours"],
            &[b"rename-threshold=30", b"theirs"],
            &[b"no-renames", b"ours"],
            &[b"find-renames=30", b"ours"],
            &[b"ours", b"ignore-space-change"],
            &[b"ours", b"patience"],
            &[b"ours", b"histogram"],
            &[b"ours", b"diff-algorithm=histogram"],
            &[b"ours", b"diff-algorithm=minimal"],
            &[b"ours", b"diff-algorithm=myers"],
        ] {
            let mut git_args = vec!["merge-tree", "--write-tree"];
            let flags: Vec<String> = opts
                .iter()
                .map(|o| format!("-X{}", String::from_utf8_lossy(o)))
                .collect();
            for f in &flags {
                git_args.push(f);
            }
            git_args.extend(["ours", "theirs"]);
            let git_out = git_command(root).args(&git_args).output()?;
            let git_tree = String::from_utf8_lossy(&git_out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            let git_clean = git_out.status.success();

            let merged = repo.merge_tree_with_options(
                BStr::new(b"ours"),
                BStr::new(b"theirs"),
                None,
                false,
                opts,
            )?;
            assert_eq!(
                merged.conflicts.is_empty(),
                git_clean,
                "{hash} {flags:?} conflict status mismatch"
            );
            assert_eq!(
                merged.id.to_string(),
                git_tree,
                "{hash} {flags:?} merged tree OID mismatch"
            );
        }

        // Invalid strategy option must fail cleanly.
        assert!(
            repo.merge_tree_with_options(
                BStr::new(b"ours"),
                BStr::new(b"theirs"),
                None,
                false,
                &[b"not-a-valid-option"],
            )
            .is_err(),
            "{hash} unknown strategy option must fail"
        );
    }

    // Scaling test: merge-tree -X rename-threshold=30 stays O(changed), never O(repo)
    // as untouched subtree width grows n / 2n / 4n.
    let mut base_reads = None;
    for width in [32usize, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "--bare", "-b", "main"])?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase"
        )?;
        for i in 0..width {
            writeln!(
                stream,
                "M 100644 inline untouched/d{i}/f.txt\ndata 4\n{i:04}"
            )?;
        }
        writeln!(stream, "M 100644 inline a.txt\ndata 10\n1\n2\n3\n4\n5\n")?;
        writeln!(
            stream,
            "commit refs/heads/ours\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 4\nours\nfrom :1\n\
             M 100644 inline a.txt\ndata 10\n1\nO\n3\n4\n5\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/theirs\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\ntheirs\nfrom :1\n\
             M 100644 inline a.txt\ndata 10\n1\nT\n3\n4\n5\n"
        )?;
        run_fast_import(root, &stream)?;
        let repo = Repository::discover_scripting(root)?;
        let (merged, work) = measure_status_perf(|| {
            repo.merge_tree_with_options(
                BStr::new(b"ours"),
                BStr::new(b"theirs"),
                None,
                false,
                &[b"rename-threshold=30", b"ours"],
            )
        });
        let merged = merged?;
        assert!(merged.conflicts.is_empty());
        assert_eq!(
            merged.id.kind(),
            ObjectId::empty_tree(HashKind::Sha1).kind()
        );
        let expected = *base_reads.get_or_insert(work.tree_reads);
        assert_eq!(
            work.tree_reads, expected,
            "merge-tree -X tree_reads must stay O(1) in untouched width (width={width})"
        );
    }

    // Regression #7 & #8:
    // - `-Xignore-cr-at-eol` must NOT ignore trailing spaces/tabs (distinct from
    //   `-Xignore-space-at-eol`).
    // - `-Xfind-renames=5` means 50% (bare decimal), while `-Xfind-renames=5%` means 5%.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let base_a = "alpha\n";
        let ours_a = "alpha   \n";
        let theirs_a = "beta\n";
        let base_r: String = (0..10)
            .map(|i| format!("line_{i:02}_unchanged\n"))
            .collect();
        let ours_r: String = (0..10)
            .map(|i| {
                if i < 3 {
                    format!("line_{i:02}_unchanged\n")
                } else {
                    format!("rewritten_{i:02}_xyz\n")
                }
            })
            .collect();
        let theirs_r = format!("{base_r}appended\n");
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase\n\
             M 100644 inline sp.txt\ndata {}\n{base_a}\
             M 100644 inline old.txt\ndata {}\n{base_r}",
            base_a.len(),
            base_r.len()
        )?;
        writeln!(
            stream,
            "commit refs/heads/ours\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 4\nours\nfrom :1\n\
             M 100644 inline sp.txt\ndata {}\n{ours_a}\
             D old.txt\n\
             M 100644 inline new.txt\ndata {}\n{ours_r}",
            ours_a.len(),
            ours_r.len()
        )?;
        writeln!(
            stream,
            "commit refs/heads/theirs\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\ntheirs\nfrom :1\n\
             M 100644 inline sp.txt\ndata {}\n{theirs_a}\
             M 100644 inline old.txt\ndata {}\n{theirs_r}",
            theirs_a.len(),
            theirs_r.len()
        )?;
        run_fast_import(root, &stream)?;
        let repo = Repository::discover_scripting(root)?;

        // Trailing spaces: ignore-space-at-eol resolves cleanly, ignore-cr-at-eol conflicts!
        for opt in [b"ignore-cr-at-eol".as_slice(), b"ignore-space-at-eol"] {
            let flag = format!("-X{}", String::from_utf8_lossy(opt));
            let git_out = git_command(root)
                .args(["merge-tree", "--write-tree", &flag, "ours", "theirs"])
                .output()?;
            let git_tree = String::from_utf8_lossy(&git_out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            let merged = repo.merge_tree_with_options(
                BStr::new(b"ours"),
                BStr::new(b"theirs"),
                None,
                false,
                &[opt],
            )?;
            assert_eq!(
                merged.conflicts.is_empty(),
                git_out.status.success(),
                "{flag}"
            );
            assert_eq!(merged.id.to_string(), git_tree, "{flag} tree OID");
            if opt == b"ignore-cr-at-eol" {
                assert!(
                    !merged.conflicts.is_empty(),
                    "ignore-cr-at-eol must still conflict on trailing spaces"
                );
            }
        }

        // Bare `5` = 50% (modify/delete conflict on ~30% file) vs `5%` (rename detected).
        for opt in [b"find-renames=5".as_slice(), b"find-renames=5%"] {
            let flag = format!("-X{}", String::from_utf8_lossy(opt));
            let git_out = git_command(root)
                .args([
                    "merge-tree",
                    "--write-tree",
                    "-Xours",
                    &flag,
                    "ours",
                    "theirs",
                ])
                .output()?;
            let git_tree = String::from_utf8_lossy(&git_out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            let merged = repo.merge_tree_with_options(
                BStr::new(b"ours"),
                BStr::new(b"theirs"),
                None,
                false,
                &[b"ours", opt],
            )?;
            assert_eq!(
                merged.conflicts.is_empty(),
                git_out.status.success(),
                "{flag}"
            );
            assert_eq!(merged.id.to_string(), git_tree, "{flag} tree OID");
        }
    }

    // Regression #9: non-linear diamond `format-patch -2 --base=<root>` must
    // emit prerequisite-patch-ids for BOTH sides matching Git and reject a
    // side-unique base commit.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/root\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nroot\nM 100644 inline r.txt\ndata 2\nr\n\
             commit refs/heads/a\nmark :2\ncommitter A <a@b.test> 1700000100 +0000\ndata 2\nA0\nfrom :1\nM 100644 inline a.txt\ndata 3\na0\n\
             commit refs/heads/b\nmark :3\ncommitter A <a@b.test> 1700000200 +0000\ndata 2\nB0\nfrom :1\nM 100644 inline b.txt\ndata 3\nb0\n\
             commit refs/heads/a\nmark :4\ncommitter A <a@b.test> 1700000300 +0000\ndata 2\nA1\nfrom :2\nM 100644 inline a.txt\ndata 6\na0\na1\n\
             commit refs/heads/b\nmark :5\ncommitter A <a@b.test> 1700000400 +0000\ndata 2\nB1\nfrom :3\nM 100644 inline b.txt\ndata 6\nb0\nb1\n\
             commit refs/heads/main\nmark :6\ncommitter A <a@b.test> 1700000500 +0000\ndata 5\nmerge\nfrom :5\nmerge :4\nM 100644 inline a.txt\ndata 6\na0\na1\n"
        )?;
        run_fast_import(root, &stream)?;
        let root_oid = git_stdout(root, &["rev-parse", "root"])?.trim().to_owned();
        let a0_oid = git_stdout(root, &["rev-parse", "a~1"])?.trim().to_owned();
        let git_fp = git_stdout(
            root,
            &[
                "format-patch",
                "--stdout",
                "-2",
                &format!("--base={root_oid}"),
            ],
        )?;
        let expected_prereqs: Vec<String> = git_fp
            .lines()
            .filter_map(|l| l.strip_prefix("prerequisite-patch-id: "))
            .map(str::to_owned)
            .collect();
        assert_eq!(expected_prereqs.len(), 2, "git must emit 2 prerequisites");

        let repo = Repository::discover_scripting(root)?;
        let patches = repo.format_patches(Some(BStr::new(b"HEAD")), Some(2))?;
        let (base_id, prereqs) =
            repo.series_base_for_patches(BStr::new(root_oid.as_bytes()), &patches)?;
        assert_eq!(base_id.to_string(), root_oid);
        let actual_prereqs: Vec<String> = prereqs.iter().map(ToString::to_string).collect();
        assert_eq!(actual_prereqs, expected_prereqs);

        // A base unique to side `a` is not an ancestor of `B1` and must fail.
        assert!(
            repo.series_base_for_patches(BStr::new(a0_oid.as_bytes()), &patches)
                .is_err()
        );
    }
    Ok(())
}
