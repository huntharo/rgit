//! W12 lane 1 (PWR-1121, PWR-1122, PWR-1127). Black-box C Git decides the
//! object listing, the validity and contents of each pack, and what `clean`
//! prints and removes.
use crate::support::{Result, copy_dir_all, git, git_command, same};
use rgit_core::store::{HotpathCounters, hotpath_counters, reset_hotpath_counters};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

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

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split(|&byte| byte == b'\n').collect()
}

fn numbered(lines: usize, changed: usize) -> String {
    (0..lines)
        .map(|line| format!("line {line} of a file, revision {}\n", changed * (line % 7)))
        .collect()
}

/// Loose objects, two packs that share objects, a tag and a replace ref.
fn layered(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    for commit in 1..=6 {
        let dir = root.join(format!("d{}", commit % 3));
        fs::create_dir_all(&dir)?;
        for file in 1..=3 {
            fs::write(
                dir.join(format!("f{file}")),
                numbered(200 + commit * file, commit),
            )?;
        }
        fs::write(root.join("top"), format!("{commit}\n"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("c{commit}")])?;
        match commit {
            2 => git(root, &["repack", "-qd"])?,
            // Keep the first pack: every object in it is now stored twice.
            4 => git(root, &["repack", "-qa"])?,
            _ => continue,
        };
    }
    git(root, &["tag", "-am", "annotated", "v1", "HEAD~1"])?;
    git(root, &["replace", "HEAD~2", "HEAD~3"])?;
    Ok(())
}

const ORDERED: &[&[&str]] = &[
    &["--batch-check"],
    &["--batch-check", "--buffer"],
    &["--batch-check", "-Z"],
    &["--batch-check=%(objecttype)%(rest)|%(objectsize)"],
    &["--batch-check", "--filter=blob:none"],
    &["--batch-check", "--filter=object:type=tree"],
];

const DISK: &str = "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)";

fn listing_matches(root: &Path, disk: bool) -> Result {
    let mut formats: Vec<&[&str]> = ORDERED.to_vec();
    if disk {
        formats.push(&[DISK]);
    }
    for format in formats {
        let args = [&["cat-file", "--batch-all-objects"], format].concat();
        same(root, &args)?;
        let args = [&args[..], &["--unordered"]].concat();
        let expected = git(root, &args)?.stdout;
        let (actual, _) = ok(root, &args, b"");
        // C Git documents no order here, only that each object appears once.
        let split = if format.contains(&"-Z") { 0 } else { b'\n' };
        let rows = |bytes: &[u8]| -> Vec<Vec<u8>> {
            let mut rows: Vec<_> = bytes.split(|&b| b == split).map(<[u8]>::to_vec).collect();
            rows.sort();
            rows
        };
        let actual = rows(&actual);
        assert_eq!(actual, rows(&expected), "{args:?}");
        if format[0] == "--batch-check" {
            let distinct: BTreeSet<_> = actual.iter().collect();
            assert_eq!(distinct.len(), actual.len(), "{args:?}");
        }
    }
    Ok(())
}

#[test]
fn batch_all_objects_listing_matches_git_across_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        layered(root, hash)?;
        // Two copies of one object can differ in stored size.
        listing_matches(root, false)?;
        git(root, &["multi-pack-index", "write"])?;
        listing_matches(root, false)?;
        git(root, &["repack", "-qad"])?;
        listing_matches(root, true)?;
        fs::write(root.join("top"), "loose again\n")?;
        git(root, &["commit", "-qam", "loose"])?;
        listing_matches(root, true)?;
    }
    Ok(())
}

fn stored(root: &Path) -> Result<(usize, usize)> {
    let counts = git(root, &["count-objects", "-v"])?.stdout;
    let field = |name: &str| -> Result<usize> {
        let text = String::from_utf8(counts.clone())?;
        let line = text.lines().find_map(|line| line.strip_prefix(name));
        Ok(line.ok_or("count-objects field")?.trim().parse()?)
    };
    Ok((field("count:")?, field("in-pack:")?))
}

#[test]
fn batch_all_objects_reads_each_stored_header_once() -> Result {
    for hash in ["sha1", "sha256"] {
        for ordered in [false, true] {
            let mut bytes = Vec::new();
            for n in [48, 96, 192] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path();
                git(root, &["init", "-qb", "main", "--object-format", hash])?;
                for version in 0..n {
                    // One path per commit keeps a long delta chain in the pack.
                    fs::write(root.join("file"), numbered(120, version))?;
                    git(root, &["add", "."])?;
                    git(root, &["commit", "-qm", "next"])?;
                }
                git(root, &["repack", "-qad", "--depth=50"])?;
                fs::write(root.join("loose"), "one loose object\n")?;
                git(root, &["add", "."])?;
                let (loose, packed) = stored(root)?;
                let mut args = vec!["cat-file", "--batch-check", "--batch-all-objects"];
                if !ordered {
                    args.push("--unordered");
                }
                let (out, work) = ok(root, &args, b"");
                assert_eq!(lines(&out).len(), loose + packed + 1);
                // A header and a delta's two size fields, never its payload
                // or the chain below it, and no whole-pack hash.
                assert_eq!(work.pack_headers, packed, "{work:?}");
                assert_eq!(work.loose_header_probes, loose, "{work:?}");
                assert_eq!(work.pack_record_reads, 0, "{work:?}");
                assert_eq!(work.object_reads, 0, "{work:?}");
                assert_eq!(work.pack_verifies, 0, "{work:?}");
                assert!(work.delta_header_bytes <= 64 * packed, "{work:?}");
                bytes.push(work.delta_header_bytes);
            }
            assert!(bytes[2] <= 4 * bytes[0] + 64, "{bytes:?}");
        }
    }
    Ok(())
}

/// Rows of `git verify-pack -v`: name, type, and whether it is a delta.
fn verified(root: &Path, pack: &[u8], name: &str) -> Result<Vec<(String, String, bool)>> {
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
        .map(|row| (row[0].to_owned(), row[1].to_owned(), row.len() > 5))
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

/// Ten commits that each rewrite the same three files, in two packs.
fn history(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    for commit in 0..10 {
        for file in 0..3 {
            let dir = root.join(format!("dir{file}"));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("rewritten"), numbered(400 + file, commit))?;
        }
        fs::write(root.join(format!("added{commit}")), numbered(30, commit))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("c{commit}")])?;
        if commit == 4 {
            git(root, &["repack", "-qad"])?;
        }
    }
    git(root, &["repack", "-qd"])?;
    Ok(())
}

#[test]
fn pack_objects_range_packs_are_strictly_valid_and_select_gits_objects() -> Result {
    const RANGE: &[u8] = b"HEAD\n^HEAD~6\n";
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        history(root, hash)?;
        let variants: &[&[&str]] = &[
            &[],
            &["--delta-base-offset"],
            &["--filter=blob:none"],
            &["--filter=blob:none", "--delta-base-offset"],
            &["--no-reuse-delta"],
            &["--no-reuse-object", "--delta-base-offset"],
            &["--window=0"],
            &["--depth=1", "--delta-base-offset"],
        ];
        for (number, flags) in variants.iter().enumerate() {
            let args = [&["pack-objects", "--stdout", "--revs", "-q"], *flags].concat();
            let (pack, work) = ok(root, &args, RANGE);
            let rows = verified(root, &pack, &format!("w12-{number}"))?;
            let filter = flags
                .iter()
                .copied()
                .find(|flag| flag.starts_with("--filter"));
            let expected = listed(root, &["HEAD", "^HEAD~6"], filter)?;
            let actual: BTreeSet<_> = rows.iter().map(|row| row.0.clone()).collect();
            assert_eq!(actual, expected, "{hash} {flags:?}");
            assert_eq!(rows.len(), expected.len(), "{hash} {flags:?}");
            let blobs = rows.iter().filter(|row| row.1 == "blob").count();
            let deltas = rows.iter().filter(|row| row.2).count();
            if filter.is_some() {
                // Filtered blobs are neither packed nor read.
                assert_eq!(blobs, 0, "{hash} {flags:?}");
                assert_eq!(work.odb_blob_reads, 0, "{hash} {flags:?} {work:?}");
                assert_eq!(work.rev_list_blob_reads, 0, "{hash} {flags:?} {work:?}");
            } else if !flags.contains(&"--window=0") {
                // Six versions of each rewritten file: with or without
                // offset deltas, later versions are stored against earlier.
                assert!(blobs >= 24 && deltas >= 12, "{hash} {flags:?} {deltas}");
            }
        }
    }
    Ok(())
}

fn import(root: &Path, blobs: usize) -> Result {
    let mut stream = Vec::new();
    stream.extend_from_slice(
        b"commit refs/heads/main\ncommitter Test <test@example.invalid> 1767225600 +0000\n\
          data 5\nbase\n",
    );
    for blob in 0..blobs {
        let data = format!("blob {blob}\n");
        write!(
            stream,
            "M 100644 inline d{}/f{blob}\ndata {}\n{data}",
            blob / 256,
            data.len()
        )?;
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(&stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

fn packs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut packs = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "pack") {
            packs.push(path);
        }
    }
    packs.sort_by_key(|path| fs::metadata(path).map(|meta| meta.len()).unwrap_or(0));
    Ok(packs)
}

#[test]
fn small_selection_of_a_large_pack_skips_the_whole_pack_hash() -> Result {
    const RANGE: &[u8] = b"HEAD\n^HEAD~4\n";
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "core.autocrlf", "false"])?;
        // Enough rows that the index is consulted by position, not loaded.
        import(root, 44_000)?;
        git(root, &["reset", "-q", "--hard"])?;
        git(root, &["repack", "-qad"])?;
        for commit in 0..6 {
            fs::write(root.join("d0/f0"), numbered(300, commit))?;
            fs::write(root.join("d1/f256"), numbered(40 + commit, commit))?;
            git(root, &["commit", "-qam", &format!("c{commit}")])?;
        }
        git(root, &["repack", "-qd"])?;
        let packs = packs(root)?;
        assert_eq!(packs.len(), 2);
        for (number, flags) in [&[][..], &["--filter=blob:none"], &["--delta-base-offset"]]
            .iter()
            .enumerate()
        {
            let args = [&["pack-objects", "--stdout", "--revs", "-q"], *flags].concat();
            let (pack, work) = ok(root, &args, RANGE);
            // Each copied record is authenticated on its own instead.
            assert_eq!(work.pack_verifies, 0, "{hash} {flags:?} {work:?}");
            assert_eq!(work.pack_verify_bytes, 0, "{hash} {flags:?} {work:?}");
            // The walk and the copy touch the range, not the 44,000 records.
            assert!(work.pack_record_reads <= 512, "{hash} {flags:?} {work:?}");
            let rows = verified(root, &pack, &format!("w12-sparse-{number}"))?;
            let filter = flags
                .first()
                .copied()
                .filter(|flag| flag.starts_with("--filter"));
            let actual: BTreeSet<_> = rows.iter().map(|row| row.0.clone()).collect();
            assert_eq!(actual, listed(root, &["HEAD", "^HEAD~4"], filter)?);
        }

        // Damage a blob of the range. The walk never opens it, so only the
        // copy's own checks stand between the record and the output.
        let small = &packs[0];
        let blob = String::from_utf8(git(root, &["rev-parse", "HEAD:d0/f0"])?.stdout)?;
        let index = small.with_extension("idx");
        let rows = git(root, &["verify-pack", "-v", index.to_str().ok_or("path")?])?.stdout;
        let rows = String::from_utf8(rows)?;
        let row = rows
            .lines()
            .find(|row| row.starts_with(blob.trim()))
            .ok_or("the blob is in the small pack")?;
        let mut fields = row.split_ascii_whitespace().skip(3);
        let stored: usize = fields.next().ok_or("stored size")?.parse()?;
        let offset: usize = fields.next().ok_or("offset")?.parse()?;
        let mut bytes = fs::read(small)?;
        bytes[offset + stored / 2] ^= 0x10;
        // Windows can mark Git's pack files read-only.
        let mut permissions = fs::metadata(small)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(small, permissions)?;
        fs::write(small, bytes)?;
        for flags in [&[][..], &["--delta-base-offset"]] {
            let args = [&["pack-objects", "--stdout", "--revs", "-q"], flags].concat();
            let (output, _) = run(root, &args, RANGE);
            assert_ne!(output.status_code, 0, "{hash} {flags:?}");
            // No trailer follows, so the prefix cannot pass for a pack.
            let path = root.join(".git/w12-damaged.pack");
            fs::write(&path, &output.stdout)?;
            let indexed = git_command(root)
                .args(["index-pack", "--strict", "-o"])
                .arg(path.with_extension("idx"))
                .arg(&path)
                .output()?;
            assert!(!indexed.status.success(), "{hash} {flags:?}");
        }
        // A blobless pack neither selects nor reads the damaged blob.
        let args = [
            "pack-objects",
            "--stdout",
            "--revs",
            "-q",
            "--filter=blob:none",
        ];
        let (pack, work) = ok(root, &args, RANGE);
        assert_eq!(work.pack_verifies, 0, "{hash} {work:?}");
        let rows = verified(root, &pack, "w12-blobless")?;
        assert!(rows.iter().all(|row| row.1 != "blob"), "{hash}");
    }
    Ok(())
}

fn untidy(root: &Path) -> Result {
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join(".gitignore"), "*.o\n")?;
    fs::write(root.join("tracked"), "tracked\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("untracked"), "untracked\n")?;
    fs::write(root.join("ignored.o"), "ignored\n")?;
    fs::create_dir_all(root.join("dir/sub"))?;
    fs::write(root.join("dir/sub/file"), "nested\n")?;
    fs::write(root.join("dir/ignored.o"), "ignored\n")?;
    Ok(())
}

fn tree(root: &Path) -> Result<BTreeSet<PathBuf>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            out.insert(path.strip_prefix(root)?.to_owned());
            if path.is_dir() {
                visit(root, &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeSet::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

#[test]
fn clean_quiet_prints_nothing_and_removes_what_git_removes() -> Result {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    fs::create_dir(&source)?;
    untidy(&source)?;
    for args in [
        &["-nq"][..],
        &["-ndxq"],
        &["-n", "--quiet"],
        &["-ndq", "-e", "untracked"],
        &["-n", "-q", "--no-quiet"],
        &["-nd", "--no-quiet", "--quiet"],
    ] {
        same(&source, &[&["clean"], args].concat())?;
    }
    for (number, (args, quiet)) in [
        (&["-fdxq"][..], true),
        (&["-fdq"], true),
        (&["-fq"], true),
        (&["-fxq"], true),
        (&["--quiet", "-f", "-d"], true),
        (&["-qfd", "-e", "untracked"], true),
        (&["-f", "-d", "-x"], false),
        (&["-f", "-d", "--quiet", "--no-quiet"], false),
    ]
    .into_iter()
    .enumerate()
    {
        let args = [&["clean"], args].concat();
        let expected = tmp.path().join(format!("git{number}"));
        let actual = tmp.path().join(format!("rgit{number}"));
        copy_dir_all(&source, &expected)?;
        copy_dir_all(&source, &actual)?;
        let oracle = git(&expected, &args)?;
        let (stdout, _) = ok(&actual, &args, b"");
        assert_eq!(stdout, oracle.stdout, "{args:?}");
        assert_eq!(stdout.is_empty(), quiet, "{args:?}");
        assert_eq!(tree(&actual)?, tree(&expected)?, "{args:?}");
        assert!(actual.join("tracked").exists());
    }
    Ok(())
}

#[test]
fn clean_quiet_still_reports_a_refusal() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    untidy(root)?;
    let before = tree(root)?;
    // Neither tool removes anything without --force, quiet or not.
    assert!(
        !git_command(root)
            .args(["clean", "-q"])
            .output()?
            .status
            .success()
    );
    let (output, _) = run(root, &["clean", "-q"], b"");
    assert_ne!(output.status_code, 0);
    assert!(!output.stderr.is_empty());
    assert_eq!(tree(root)?, before);
    Ok(())
}
