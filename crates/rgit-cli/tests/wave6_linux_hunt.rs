//! Replayable black-box histories and publication boundaries (PWR-1063–1068).
use crate::support::{Result, git, git_command, rgit, same};
use crate::w50_read_hotspot_audit::{SplitMix64, import, init, runs};
use std::{fs, io::Write, path::Path};

fn scenario(seed: u64, hash: &str) -> Result {
    let dir = init(hash)?;
    let root = dir.path();
    let mut rng = SplitMix64(seed);
    let mut stream = Vec::new();
    let mut line = 0;
    let n = 6 + rng.below(7);
    for i in 1..=n {
        let title = ["wide 界字", "e\u{301}cole", "x", "crab 🦀 test"][rng.below(4)];
        let msg = format!("{title} {i}");
        let ts = 1700000000 + rng.below(6);
        write!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter T <a@b> {ts} +0000\ndata {}\n{msg}\n",
            msg.len()
        )?;
        if i > 1 {
            writeln!(stream, "from :{}", i - 1)?;
        }
        if rng.chance(50) || i == 1 {
            line = i;
        }
        let blob = format!("start\nrow {line}\nend {i}\n");
        write!(stream, "M 100644 inline f\ndata {}\n{blob}\n\n", blob.len())?;
        if i == 1 || rng.chance(25) {
            write!(stream, "reset refs/tags/v{i}\nfrom :{i}\n\n")?;
        }
    }
    import(root, &stream)?;
    git(root, &["reset", "--hard", "HEAD"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    if rng.chance(50) {
        git(root, &["pack-refs", "--all"])?;
    }
    let range = format!("HEAD~{}..HEAD", 1 + rng.below(n - 1));
    let width = 2 + rng.below(10);
    let fmt = format!(
        "--format=%<({width},trunc)%s|%>({width},ltrunc)%s|%><({width},mtrunc)%s|%(describe:tags,match=v*)|%D"
    );
    let limit = format!("-{}", 1 + rng.below(4));
    let decor = [
        "--decorate-refs=tags/v*",
        "--decorate-refs-exclude=tags/v1",
        "--decorate-refs=refs/heads/*",
    ][rng.below(3)];
    same(root, &["log", "--ancestry-path", &range, &fmt, decor])?;
    same(root, &["log", &limit, "--format=%H", "-L", "2,2:f"])?;
    let mask = ["--no-flags", "--flags", "--sq"][rng.below(3)];
    same(
        root,
        &[
            "rev-parse",
            "HEAD",
            "--no-revs",
            mask,
            "--max-count=3",
            "--foo",
            &range,
            "--",
            "f",
            "-x",
        ],
    )?;
    let prefix = ["--no-prefix", "--src-prefix=x/", "--dst-prefix=y/"][rng.below(3)];
    same(
        root,
        &[
            "diff",
            "--src-prefix=before/",
            "--dst-prefix=after/",
            prefix,
            &range,
        ],
    )?;
    fs::remove_file(root.join("f"))?;
    fs::create_dir(root.join("f"))?;
    for i in 0..rng.below(4) {
        fs::write(root.join(format!("f/child{i}")), b"new")?;
    }
    same(root, &["status", "--porcelain", "-z"])?;
    fs::remove_dir_all(root.join("f"))?;
    // Construct real stages from three distinct history blobs without
    // depending on a merge strategy or sharing either side's writes.
    let mut stages = Vec::new();
    for i in 1..=3 {
        if i == 2 && rng.chance(15) {
            continue;
        }
        let oid = git(root, &["rev-parse", &format!("HEAD~{i}:f")])?.stdout;
        writeln!(
            stages,
            "100644 {} {i}\tf",
            std::str::from_utf8(&oid)?.trim()
        )?;
    }
    git(root, &["update-index", "--force-remove", "f"])?;
    install_stages(root, &stages)?;
    let before = git(root, &["ls-files", "-u", "-z"])?.stdout;
    assert!(!before.is_empty());
    for stage in ["--ours", "--theirs"] {
        let args = ["restore", stage, "--", "f"];
        fs::write(root.join("f"), b"dirty")?;
        git(root, &args)?;
        let leaf = || -> Result<_> {
            Ok(root
                .join("f")
                .try_exists()?
                .then(|| fs::read(root.join("f")))
                .transpose()?)
        };
        let expected = leaf()?;
        fs::write(root.join("f"), b"dirty")?;
        let actual = rgit(root, &args)?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(leaf()?, expected, "{stage}");
        assert_eq!(git(root, &["ls-files", "-u", "-z"])?.stdout, before);
    }
    let mut initial = String::from("[multi]\n");
    for _ in 0..1 + rng.below(7) {
        initial.push_str(
            [
                " k = one\n",
                " k = two\n",
                " k = \"one\" # note\n",
                " ; comment\n",
                "[multi]\n",
            ][rng.below(5)],
        );
    }
    let value = ["a b", " # literal", "abc", "a\tb"][rng.below(4)];
    let pattern = ["^one$", "two", "!one", ".*"][rng.below(4)];
    for args in [
        &["--replace-all", "multi.k", value, pattern][..],
        &["--rename-section", "multi", "new.Sub section"],
    ] {
        compare_edit(root, initial.as_bytes(), args)?;
    }
    Ok(())
}

fn install_stages(root: &Path, stages: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("index-info")?.write_all(stages)?;
    assert!(child.wait()?.success());
    Ok(())
}

fn compare_edit(root: &Path, initial: &[u8], args: &[&str]) -> Result {
    let file = root.join("edit");
    let args = [&["config", "--file", "edit"][..], args].concat();
    fs::write(&file, initial)?;
    let expected = git_command(root).args(&args).output()?;
    let bytes = fs::read(&file)?;
    fs::write(&file, initial)?;
    let actual = rgit(root, &args)?;
    assert_eq!(
        (
            actual.status.code(),
            actual.stdout,
            actual.stderr,
            fs::read(&file)?
        ),
        (
            expected.status.code(),
            expected.stdout,
            expected.stderr,
            bytes
        ),
        "{args:?}, input {:?}",
        String::from_utf8_lossy(initial)
    );
    Ok(())
}

#[test]
fn seeded_linux_commands_match_git_in_both_hash_formats() -> Result {
    for seed in 1063..1063 + runs(2)? {
        for hash in ["sha1", "sha256"] {
            eprintln!("Wave 6 seed={seed} hash={hash}");
            scenario(seed, hash)?;
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn config_cas_and_crash_cuts_preserve_complete_snapshots() -> Result {
    use crate::lifecycle_support::crash::{Paused, expect_abort};
    use std::process::Command;
    for args in [
        ["config", "--replace-all", "multi.k", "new"],
        ["config", "--rename-section", "multi", "renamed"],
    ] {
        let dir = init("sha256")?;
        let root = dir.path();
        let path = root.join(".git/config");
        let lock = root.join(".git/config.lock");
        let mut old = fs::read(&path)?;
        old.extend_from_slice(b"[multi]\n k = a\n k = b\n");
        fs::write(&path, &old)?;
        git(root, &args)?;
        let new = fs::read(&path)?;
        assert_ne!(old, new);
        let start = || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("none"));
            cmd
        };
        fs::write(&path, &old)?;
        let writer = Paused::spawn(&mut start(), "config.before-publish")?;
        assert_eq!(fs::read(&lock)?, new);
        let other = [old.as_slice(), b"# external edit\n"].concat();
        fs::write(&path, &other)?;
        assert!(!writer.release()?.status.success());
        assert_eq!(fs::read(&path)?, other);
        assert!(!lock.exists());
        for cut in ["lock.before-rename", "lock.after-rename"] {
            fs::write(&path, &old)?;
            let out = start().env("RGIT_FAILPOINT", cut).output()?;
            expect_abort(&out, cut)?;
            if cut == "lock.before-rename" {
                assert_eq!(fs::read(&path)?, old);
                assert_eq!(fs::read(&lock)?, new);
                assert!(!start().output()?.status.success());
                assert_eq!(fs::read(&lock)?, new);
                // The harness owns the terminated child and its stale lock.
                fs::remove_file(&lock)?;
                assert!(start().output()?.status.success());
            }
            assert_eq!(fs::read(&path)?, new);
            assert!(!lock.exists());
            git(root, &["config", "--local", "--list"])?;
        }
    }
    Ok(())
}

#[test]
fn bounded_history_checks_visited_generations_and_verify_checks_checksum() -> Result {
    let dir = init("sha256")?;
    let root = dir.path();
    let mut stream = Vec::new();
    const ROWS: usize = 32 * 1024 + 2;
    for i in 1..=ROWS {
        write!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter T <a@b> {} +0000\ndata 3\nxyz\n",
            1700000000 + i
        )?;
        if i == 1 {
            writeln!(stream, "M 100644 inline f\ndata 2\nx\n")?;
        } else {
            writeln!(stream, "from :{}", i - 1)?;
        }
        if i == ROWS {
            writeln!(stream, "M 100644 inline f\ndata 2\ny\n")?;
        }
        writeln!(stream)?;
    }
    import(root, &stream)?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    // Exercise the large-graph probe with expressions requiring expansion.
    let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
    git(root, &["update-ref", "--create-reflog", "HEAD", "HEAD~2"])?;
    git(
        root,
        &["update-ref", "HEAD", std::str::from_utf8(&tip)?.trim()],
    )?;
    for rev in ["HEAD@{1}..HEAD", "HEAD^{/x..}"] {
        same(root, &["rev-list", "--count", "--first-parent", rev])?;
    }
    let file = root.join(".git/objects/info/commit-graph");
    let bytes = fs::read(&file)?;
    assert!(bytes.len() >= 1024 * 1024, "must exercise a large layer");
    let entry = bytes[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(bytes[6] as usize)
        .find(|e| &e[..4] == b"CDAT")
        .ok_or("CDAT")?;
    let data = u64::from_be_bytes(entry[4..].try_into()?) as usize;
    let end = bytes.len() - 32;
    let mut checksum = bytes.clone();
    checksum[end] ^= 1;
    let mut generation = bytes.clone();
    // A valid checksum must not mask an invalid level on the visited tip.
    let id = rgit_core::ObjectId::from_hex(tip.trim_ascii())?;
    let names = bytes[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(bytes[6] as usize)
        .find(|e| &e[..4] == b"OIDL")
        .ok_or("OIDL")?;
    let start = u64::from_be_bytes(names[4..].try_into()?) as usize;
    let pos = bytes[start..data]
        .as_chunks::<32>()
        .0
        .iter()
        .position(|row| row == id.as_slice())
        .ok_or("tip")?;
    let level = data + pos * (32 + 16) + 32 + 8;
    generation[level..level + 4].fill(0);
    let digest = crate::lifecycle_support::sha::sha256(&generation[..end]);
    generation[end..].copy_from_slice(&digest);
    fs::rename(&file, file.with_extension("clean"))?;
    for args in [
        &[
            "log",
            "-1",
            "--format=%H",
            "--ancestry-path",
            "HEAD~5..HEAD",
        ][..],
        &[
            "log",
            "-1",
            "--format=%H",
            "--no-patch",
            "-L",
            "1,1:f",
            "HEAD",
        ],
    ] {
        fs::write(&file, &bytes)?;
        same(root, args)?;
        fs::write(&file, &checksum)?;
        same(root, args)?;
        assert!(!rgit(root, &["commit-graph", "verify"])?.status.success());
        fs::write(&file, &generation)?;
        let out = rgit(root, args)?;
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{args:?}: {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("generation"),
            "{out:?}"
        );
    }
    Ok(())
}

#[test]
fn replace_all_places_new_key_before_empty_section_trivia() -> Result {
    let dir = init("sha1")?;
    for raw in [
        "[multi] # note\n# next\n",
        "[multi]\t;first\n[next]\n",
        "[multi]  \n",
        "[multi]\r\n",
        "[multi]",
        "[multi] k = 1 # keep\n",
        "[multi]\n k = v\\\n1\n z = last\n",
    ] {
        compare_edit(
            dir.path(),
            raw.as_bytes(),
            &["--replace-all", "multi.new", "value"],
        )?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn mapped_config_edits_and_side_projection_keep_index_stages() -> Result {
    use crate::lifecycle_support::{model::Hash, observe};
    use crate::lifecycle_write_gates::apfs;
    for hash in Hash::ALL {
        for phase in ["live", "final-unmap"] {
            for side in ["--ours", "--theirs"] {
                let mut fixture = apfs::mapped_fixture(hash)?;
                let root = fixture.root();
                git(&root, &["config", "wave.key", "before"])?;
                let ours = git(&root, &["rev-parse", "HEAD:mapped"])?.stdout;
                fs::write(root.join("other"), b"other side\n")?;
                let theirs = git(&root, &["hash-object", "-w", "other"])?.stdout;
                git(&root, &["update-index", "--force-remove", "mapped"])?;
                let mut stages = Vec::new();
                for (n, oid) in [(2, ours), (3, theirs)] {
                    writeln!(
                        stages,
                        "100644 {} {n}\tmapped",
                        std::str::from_utf8(&oid)?.trim()
                    )?;
                }
                install_stages(&root, &stages)?;
                let index = git(&root, &["ls-files", "-u", "-z"])?.stdout;
                let args = [
                    &["config", "--replace-all", "wave.key", "after"][..],
                    &["config", "--rename-section", "wave", "moved"],
                    &["restore", side, "--", "mapped"],
                ];
                let commands = args.map(|args| {
                    let mut cmd = vec![
                        env!("CARGO_BIN_EXE_rgit").to_owned(),
                        "-C".into(),
                        root.display().to_string(),
                    ];
                    cmd.extend(args.iter().map(|s| s.to_string()));
                    cmd
                });
                let evidence = apfs::map_and_run(&root, phase, fixture.model.tick(), &commands)?;
                if let Some(reason) = evidence.skipped {
                    eprintln!("SKIP: {reason}");
                    return Ok(());
                }
                assert!(
                    evidence.results.iter().all(|r| r.0 == 0),
                    "{:?}",
                    evidence.results
                );
                assert_eq!(
                    git(&root, &["config", "--get", "moved.key"])?.stdout,
                    b"after\n"
                );
                assert_eq!(git(&root, &["ls-files", "-u", "-z"])?.stdout, index);
                let source = if side == "--ours" {
                    ":2:mapped"
                } else {
                    ":3:mapped"
                };
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    git(&root, &["cat-file", "blob", source])?.stdout
                );
                observe::fsck(&root)?;
                eprintln!("APFS {phase} {} {side}", hash.name());
            }
        }
    }
    Ok(())
}
