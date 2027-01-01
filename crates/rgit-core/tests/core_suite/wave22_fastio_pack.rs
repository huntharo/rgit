use std::{fs, io::Cursor, path::Path};

use crate::common::{Result, git};
use rgit_core::{
    ObjectId, Repository,
    maintenance::RepackOptions,
    plumbing::{ObjectReader, parse_exact_oid},
    store::{HashKind, hotpath_counters, reset_hotpath_counters},
    write::fast_io::{ExportOptions, ImportOptions, last_fast_import_work},
};

fn build_fast_import_stream(commits: usize, files: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(commits * 256);
    use std::io::Write;
    for i in 0..commits {
        let mark = i + 1;
        let _ = writeln!(out, "commit refs/heads/main");
        let _ = writeln!(out, "mark :{mark}");
        let _ = writeln!(
            out,
            "committer Wave22 <w22@example.com> {} +0000",
            1_700_000_000 + i
        );
        let msg = format!("commit {i}\n");
        let _ = writeln!(out, "data {}", msg.len());
        out.extend_from_slice(msg.as_bytes());
        if i == 0 {
            for f in 0..files {
                let body = format!("seed-{f}\n");
                let _ = writeln!(out, "M 100644 inline dir{}/file{f}.txt", f % 4);
                let _ = writeln!(out, "data {}", body.len());
                out.extend_from_slice(body.as_bytes());
            }
        } else {
            let f = i % files;
            let body = format!("rev-{i}-file-{f}\n");
            let _ = writeln!(out, "M 100644 inline dir{}/file{f}.txt", f % 4);
            let _ = writeln!(out, "data {}", body.len());
            out.extend_from_slice(body.as_bytes());
        }
    }
    out.extend_from_slice(b"done\n");
    out
}

fn count_loose_files(objects_dir: &Path) -> Result<usize> {
    let mut total = 0usize;
    for entry in fs::read_dir(objects_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()) && entry.file_type()?.is_dir() {
            for item in fs::read_dir(entry.path())? {
                if item?.file_type()?.is_file() {
                    total += 1;
                }
            }
        }
    }
    Ok(total)
}

#[test]
fn fast_import_streams_single_pack_and_scales_linearly_with_commits() -> Result {
    for format in ["sha1", "sha256"] {
        let mut encodes = Vec::new();
        for commits in [40usize, 80, 160] {
            let stream = build_fast_import_stream(commits, 24);
            let rgit_dir = tempfile::tempdir()?;
            let git_dir = tempfile::tempdir()?;
            git(
                rgit_dir.path(),
                &["init", "--bare", "-q", "--object-format", format],
            )?;
            git(
                git_dir.path(),
                &["init", "--bare", "-q", "--object-format", format],
            )?;

            let repo = Repository::discover(rgit_dir.path())?;
            let stats = repo.fast_import(
                Cursor::new(stream.as_slice()),
                &ImportOptions {
                    require_done: true,
                    ..ImportOptions::default()
                },
            )?;
            let work = last_fast_import_work();
            assert!(stats.objects >= commits);
            assert_eq!(stats.refs, 1);
            assert_eq!(
                count_loose_files(&rgit_dir.path().join("objects"))?,
                0,
                "fast-import should stream directly into a pack without loose files ({format})"
            );
            let packs: Vec<_> = fs::read_dir(rgit_dir.path().join("objects/pack"))?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "pack"))
                .collect();
            assert_eq!(packs.len(), 1, "expected 1 published pack ({format})");
            encodes.push(work.tree_encodes);

            // Compare imported commit OID & fsck against black-box C Git.
            let mut child = crate::common::git_command(git_dir.path())
                .args(["fast-import", "--quiet"])
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            {
                use std::io::Write;
                let mut stdin = child.stdin.take().ok_or("missing git stdin")?;
                stdin.write_all(&stream)?;
            }
            assert!(child.wait()?.success());

            let expected_tip = git(git_dir.path(), &["rev-parse", "refs/heads/main"])?.stdout;
            let actual_tip = git(rgit_dir.path(), &["rev-parse", "refs/heads/main"])?.stdout;
            assert_eq!(actual_tip, expected_tip, "tip mismatch for {format}");
            let fsck = git(rgit_dir.path(), &["fsck", "--strict"])?;
            assert!(
                fsck.status.success(),
                "fsck failed ({format}): {}",
                String::from_utf8_lossy(&fsck.stderr)
            );
        }
        // Incremental dirty-tree encoding must scale linearly with commits (n, 2n, 4n).
        assert!(
            encodes[1] <= encodes[0] * 2 + 20 && encodes[2] <= encodes[1] * 2 + 20,
            "tree_encodes scaled super-linearly for {format}: {encodes:?}"
        );
    }
    Ok(())
}

#[test]
fn fast_import_malformed_stream_leaves_existing_repo_unchanged() -> Result {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        git(
            dir.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;
        let repo = Repository::discover(dir.path())?;
        let seed = build_fast_import_stream(4, 4);
        repo.fast_import(
            Cursor::new(seed.as_slice()),
            &ImportOptions {
                require_done: true,
                ..ImportOptions::default()
            },
        )?;
        let before_tip = git(dir.path(), &["rev-parse", "refs/heads/main"])?.stdout;
        let before_pack_entries: Vec<_> = fs::read_dir(dir.path().join("objects/pack"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.file_name())
            .collect();

        // Stream with a valid commit followed by a truncated data payload.
        let malformed = b"commit refs/heads/main\n\
mark :1\n\
committer Broken <b@example.com> 1700000999 +0000\n\
data 10\n\
short\n\
M 100644 inline broken.txt\n\
data 9999\n\
truncated";
        let err = repo.fast_import(
            Cursor::new(malformed.as_slice()),
            &ImportOptions {
                force: true,
                require_done: true,
                ..ImportOptions::default()
            },
        );
        assert!(err.is_err(), "malformed stream must fail ({format})");

        let after_tip = git(dir.path(), &["rev-parse", "refs/heads/main"])?.stdout;
        assert_eq!(after_tip, before_tip, "ref mutated on failure ({format})");
        let after_pack_entries: Vec<_> = fs::read_dir(dir.path().join("objects/pack"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            after_pack_entries, before_pack_entries,
            "stray pack/tmp file left after malformed import ({format})"
        );
        assert!(git(dir.path(), &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}

#[test]
fn fast_export_merge_dag_matches_git_round_trip() -> Result {
    for format in ["sha1", "sha256"] {
        let src = tempfile::tempdir()?;
        git(
            src.path(),
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        git(src.path(), &["config", "gc.auto", "0"])?;
        git(src.path(), &["config", "maintenance.auto", "false"])?;
        git(src.path(), &["config", "user.name", "Wave22"])?;
        git(src.path(), &["config", "user.email", "w22@example.com"])?;
        fs::write(src.path().join("base.txt"), b"v1\n")?;
        git(src.path(), &["add", "."])?;
        git(src.path(), &["commit", "-qm", "root"])?;

        // Create two diverging branches and merge them back.
        git(src.path(), &["checkout", "-qb", "side"])?;
        fs::create_dir_all(src.path().join("nested"))?;
        fs::write(src.path().join("nested/side.txt"), b"side-branch\n")?;
        git(src.path(), &["add", "."])?;
        git(src.path(), &["commit", "-qm", "side commit"])?;

        git(src.path(), &["checkout", "-q", "main"])?;
        for i in 0..8 {
            fs::write(src.path().join(format!("m{i}.txt")), format!("main-{i}\n"))?;
            git(src.path(), &["add", "."])?;
            git(src.path(), &["commit", "-qm", &format!("main {i}")])?;
        }
        git(
            src.path(),
            &["merge", "--no-ff", "-qm", "merge side", "side"],
        )?;
        git(src.path(), &["tag", "-a", "-m", "v1 tag", "v1.0"])?;

        let repo = Repository::discover(src.path())?;
        let mut exported = Vec::new();
        let mut warnings = Vec::new();
        repo.fast_export(
            &ExportOptions {
                all: true,
                ..ExportOptions::default()
            },
            &mut exported,
            &mut warnings,
        )?;
        assert!(warnings.is_empty());

        // Re-import rgit's export into a fresh bare repo using C Git and compare every ref + tree.
        let dst = tempfile::tempdir()?;
        git(
            dst.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;
        let mut child = crate::common::git_command(dst.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().ok_or("missing git stdin")?;
            stdin.write_all(&exported)?;
        }
        assert!(child.wait()?.success());

        let expected_refs = git(
            src.path(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(objecttype)",
            ],
        )?
        .stdout;
        let actual_refs = git(
            dst.path(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(objecttype)",
            ],
        )?
        .stdout;
        assert_eq!(
            actual_refs, expected_refs,
            "round-trip refs mismatch ({format})"
        );
        assert!(git(dst.path(), &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}

#[test]
fn repack_adf_is_deterministic_across_thread_counts() -> Result {
    for format in ["sha1", "sha256"] {
        // 300 commits exercises giant commit-group chunking (> MAX_COMMIT_GROUP_CHUNK = 256)
        // and short-commit delta skipping.
        let stream = build_fast_import_stream(300, 16);
        let r1 = tempfile::tempdir()?;
        let r2 = tempfile::tempdir()?;
        for dir in [r1.path(), r2.path()] {
            git(dir, &["init", "--bare", "-q", "--object-format", format])?;
            let repo = Repository::discover(dir)?;
            repo.fast_import(
                Cursor::new(stream.as_slice()),
                &ImportOptions {
                    require_done: true,
                    ..ImportOptions::default()
                },
            )?;
        }
        git(r1.path(), &["config", "pack.threads", "1"])?;
        git(r2.path(), &["config", "pack.threads", "4"])?;

        let opts = RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..RepackOptions::default()
        };
        Repository::discover(r1.path())?.repack(opts)?;
        Repository::discover(r2.path())?.repack(opts)?;

        let read_pack_files = |dir: &Path| -> Result<Vec<(String, Vec<u8>)>> {
            let mut out = Vec::new();
            for entry in fs::read_dir(dir.join("objects/pack"))? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                out.push((name, fs::read(entry.path())?));
            }
            out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        };
        assert_eq!(
            read_pack_files(r1.path())?,
            read_pack_files(r2.path())?,
            "repack -adf must be byte-identical for pack.threads=1 vs 4 ({format})"
        );
        assert!(git(r1.path(), &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}

#[test]
fn batch_headers_parse_exact_oid_and_count_objects_match_git() -> Result {
    for (format, hash) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let hex_len = hash.byte_len() * 2;
        assert!(parse_exact_oid(hash, &vec![b'0'; hex_len]).is_none());
        assert!(parse_exact_oid(hash, b"not-a-hash").is_none());
        let upper = format!("{}aB", "12".repeat(hash.byte_len() - 1));
        let parsed = parse_exact_oid(hash, upper.as_bytes()).ok_or("valid uppercase hex")?;
        assert_eq!(parsed, ObjectId::from_hex(upper.as_bytes())?);

        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "user.name", "Wave22"])?;
        git(root, &["config", "user.email", "w22@example.com"])?;
        for i in 0..48 {
            fs::write(root.join(format!("f{i}.txt")), format!("payload-{i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "packed"])?;
        // Repack WITHOUT `-d` so loose copies of the packed objects remain on disk
        // and both Git and rgit report `prune-packable > 0`.
        git(root, &["repack", "-aq"])?;

        // Also create 48 loose-only objects (spreading across >=32 fanout dirs) + 1 garbage.
        for i in 0..48 {
            let p = root.join("tmp.bin");
            fs::write(&p, format!("loose-only-{i}\n"))?;
            git(root, &["hash-object", "-w", "tmp.bin"])?;
        }
        let garbage_dir = root.join(".git/objects/00");
        fs::create_dir_all(&garbage_dir)?;
        fs::write(garbage_dir.join("not_an_oid"), b"junk")?;

        // Verify batch_info_exact work counts and exact Git parity.
        let all_raw = git(
            root,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
        )?
        .stdout;
        let ids: Vec<ObjectId> = all_raw
            .split(|&b| b == b'\n')
            .filter(|s| !s.is_empty())
            .map(|s| parse_exact_oid(hash, s).ok_or("valid oid"))
            .collect::<std::result::Result<_, _>>()?;
        let repo = Repository::discover(root)?;
        let mut reader = ObjectReader::new(&repo)?;
        reader.expect_long_walk();
        reset_hotpath_counters();
        let infos = reader.batch_info_exact(&ids)?;
        assert_eq!(infos.len(), ids.len());
        assert!(infos.iter().all(|v| v.is_some()));
        let work = hotpath_counters();
        assert_eq!(
            work.pack_record_reads, 0,
            "batch headers must not inflate payloads"
        );
        assert!(work.pack_headers <= ids.len());

        // Verify count_objects(true) matches C Git count-objects -v on loose, packed, prune-packable & garbage.
        let counts = repo.count_objects(true)?;
        let git_co = String::from_utf8(git(root, &["count-objects", "-v"])?.stdout)?;
        let field = |key: &str| -> Result<usize> {
            for line in git_co.lines() {
                if let Some(rest) = line.strip_prefix(key) {
                    return Ok(rest.trim().parse()?);
                }
            }
            Err(format!("missing {key} in {git_co}").into())
        };
        assert_eq!(counts.loose, field("count:")?, "{format}");
        assert_eq!(counts.packed, field("in-pack:")?, "{format}");
        assert_eq!(counts.packs, field("packs:")?, "{format}");
        assert_eq!(counts.prune_packable, field("prune-packable:")?, "{format}");
        assert_eq!(counts.garbage, field("garbage:")?, "{format}");
        assert!(counts.prune_packable >= 2);
        assert_eq!(counts.garbage, 1);
    }
    Ok(())
}

#[test]
fn fast_export_parallel_batch_matches_git_round_trip() -> Result {
    for format in ["sha1", "sha256"] {
        let src = tempfile::tempdir()?;
        git(
            src.path(),
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        // Build 80 commits (>= PARALLEL_BATCH_MIN = 64) with merges, deletions,
        // and shared/repeated blobs so the parallel commit-batch worker path runs.
        let mut stream = Vec::new();
        use std::io::Write;
        writeln!(stream, "blob\nmark :1\ndata 12\nshared-blob\n")?;
        let mut mark = 2usize;
        let mut main_marks = Vec::new();
        let mut side_mark = None;
        for i in 0..76usize {
            let m = mark;
            mark += 1;
            let ts = 1_700_000_000 + i * 10;
            let msg = format!("main commit {i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{m}\ncommitter Wave22 <w22@example.invalid> {ts} +0000\ndata {}\n{msg}",
                msg.len()
            )?;
            if let Some(&prev) = main_marks.last() {
                writeln!(stream, "from :{prev}")?;
            }
            let payload = format!("payload-{i:03}\n");
            writeln!(
                stream,
                "M 100644 inline dir{}/file_{i:03}.txt\ndata {}\n{payload}",
                i % 4,
                payload.len()
            )?;
            writeln!(stream, "M 100644 :1 shared/copy_{}.txt", i % 5)?;
            if i >= 10 && i % 7 == 0 {
                writeln!(stream, "D dir{}/file_{:03}.txt", (i - 5) % 4, i - 5)?;
            }
            main_marks.push(m);
            if i == 20 {
                // Fork a side branch with 3 commits, merged back later.
                let mut prev = m;
                for s in 0..3usize {
                    let sm = mark;
                    mark += 1;
                    let sts = ts + 1 + s;
                    let smsg = format!("side commit {s}\n");
                    writeln!(
                        stream,
                        "commit refs/heads/side\nmark :{sm}\ncommitter Wave22 <w22@example.invalid> {sts} +0000\ndata {}\n{smsg}from :{prev}",
                        smsg.len()
                    )?;
                    let spayload = format!("side-payload-{s}\n");
                    writeln!(
                        stream,
                        "M 100644 inline side/s{s}.txt\ndata {}\n{spayload}",
                        spayload.len()
                    )?;
                    writeln!(stream, "M 100644 :1 side/shared.txt")?;
                    prev = sm;
                }
                side_mark = Some(prev);
            }
        }
        // Merge side branch into main (commit #80).
        let merge_mark = mark;
        let mts = 1_700_002_000;
        let mmsg = "merge side into main\n";
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{merge_mark}\ncommitter Wave22 <w22@example.invalid> {mts} +0000\ndata {}\n{mmsg}from :{}\nmerge :{}",
            mmsg.len(),
            main_marks.last().ok_or("main mark")?,
            side_mark.ok_or("side mark")?
        )?;
        writeln!(stream, "M 100644 :1 merged_shared.txt")?;
        writeln!(stream, "done")?;

        let mut import_child = crate::common::git_command(src.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        import_child
            .stdin
            .take()
            .ok_or("git fast-import stdin")?
            .write_all(&stream)?;
        assert!(import_child.wait()?.success());

        let repo = Repository::discover(src.path())?;
        let mut exported = Vec::new();
        let mut warnings = Vec::new();
        repo.fast_export(
            &ExportOptions {
                all: true,
                ..ExportOptions::default()
            },
            &mut exported,
            &mut warnings,
        )?;
        assert!(warnings.is_empty());

        let dst = tempfile::tempdir()?;
        git(
            dst.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;
        let mut child = crate::common::git_command(dst.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("dst fast-import stdin")?
            .write_all(&exported)?;
        assert!(child.wait()?.success());

        let expected_refs = git(
            src.path(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(objecttype)",
            ],
        )?
        .stdout;
        let actual_refs = git(
            dst.path(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(objecttype)",
            ],
        )?
        .stdout;
        assert_eq!(
            actual_refs, expected_refs,
            "parallel fast-export round-trip refs mismatch ({format})"
        );
        assert!(git(dst.path(), &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}
