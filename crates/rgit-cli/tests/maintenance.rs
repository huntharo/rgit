//! Independent C Git format, maintenance lifecycle and APFS oracles.
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
    time::{Duration, UNIX_EPOCH},
};
use support::{Result, git, git_command, rgit};

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn fixture(hash: &str, refs: &str) -> Result<Option<tempfile::TempDir>> {
    let root = tempfile::tempdir()?;
    let mut args = vec!["init", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let out = git_command(root.path()).args(args).output()?;
    if refs == "reftable"
        && !out.status.success()
        && String::from_utf8_lossy(&out.stderr).contains("unknown option")
    {
        eprintln!("SKIP: installed C Git cannot initialize reftable ({hash})");
        return Ok(None);
    }
    assert!(
        out.status.success(),
        "{hash}/{refs}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // C Git's `commit` (and other porcelain) spawns a detached
    // `maintenance run --auto`, which briefly holds
    // `objects/maintenance.lock` and races rgit's `gc` and `maintenance run`
    // for it. rgit reads neither key, only `maintenance.<task>.auto`.
    git(root.path(), &["config", "maintenance.auto", "false"])?;
    git(root.path(), &["config", "gc.auto", "0"])?;
    fs::write(root.path().join("tracked"), b"initial\n")?;
    git(root.path(), &["add", "tracked"])?;
    git(root.path(), &["commit", "-qm", "baseline"])?;
    Ok(Some(root))
}

fn text(out: Output) -> Result<String> {
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

fn ids(root: &Path) -> Result<BTreeSet<String>> {
    let out = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?;
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn paths(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|actual| actual == ext) {
            result.push(path);
        }
    }
    result.sort_unstable();
    Ok(result)
}

fn pack_oracle(root: &Path) -> Result {
    git(root, &["fsck", "--strict"])?;
    for idx in paths(root, "idx")? {
        git(
            root,
            &["verify-pack", "-v", idx.to_str().ok_or("pack filename")?],
        )?;
    }
    git(root, &["multi-pack-index", "verify"])?;
    Ok(())
}

fn loose_path(root: &Path, oid: &str) -> PathBuf {
    root.join(".git/objects").join(&oid[..2]).join(&oid[2..])
}

fn orphan(root: &Path, name: &str) -> Result<String> {
    fs::write(root.join(name), name.as_bytes())?;
    let oid = text(git(root, &["hash-object", "-w", name])?)?;
    fs::remove_file(root.join(name))?;
    Ok(oid)
}

#[test]
fn already_packed_deltas_are_reused_without_changing_the_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let Some(temp) = fixture(hash, refs)? else {
                continue;
            };
            let root = temp.path();
            let base: String = (0..500).map(|line| format!("record {line:04}\n")).collect();
            for revision in 0..12 {
                fs::write(root.join("tracked"), format!("{base}revision {revision}\n"))?;
                git(root, &["commit", "-qam", &format!("revision {revision}")])?;
            }
            git(
                root,
                &["-c", "repack.useDeltaBaseOffset=true", "repack", "-ad"],
            )?;
            let indexes = paths(root, "idx")?;
            let [index] = indexes.as_slice() else {
                return Err("expected one indexed pack".into());
            };
            let records = text(git(
                root,
                &["verify-pack", "-v", index.to_str().ok_or("index path")?],
            )?)?;
            assert!(
                records
                    .lines()
                    .any(|line| line.split_whitespace().count() == 7)
            );
            let before = fs::read(index.with_extension("pack"))?;
            let index_bytes = fs::read(index)?;
            let objects = ids(root)?;
            ok(root, &["repack", "-ad"])?;
            assert_eq!(paths(root, "idx")?, indexes);
            assert_eq!(fs::read(index)?, index_bytes);
            assert_eq!(fs::read(index.with_extension("pack"))?, before);
            assert_eq!(ids(root)?, objects);
            pack_oracle(root)?;
            ok(root, &["fsck", "--full"])?;
        }
    }
    Ok(())
}

// upstream=t7705
#[test]
fn maintenance_round_trips_both_hashes_and_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let Some(temp) = fixture(hash, refs)? else {
                continue;
            };
            let root = temp.path();
            if refs == "reftable" {
                git(root, &["config", "reftable.autoCompact", "false"])?;
            }
            git(root, &["tag", "-am", "independent annotated tag", "v1"])?;
            if refs == "files" {
                git(root, &["pack-refs", "--all"])?;
            }
            git(root, &["repack", "-ad"])?;
            fs::write(root.join("tracked"), b"second\n")?;
            git(root, &["commit", "-qam", "second"])?;
            let before = ids(root)?;
            ok(root, &["repack", "--write-midx"])?;
            assert_eq!(paths(root, "idx")?.len(), 2, "{hash}/{refs}");
            assert_eq!(ids(root)?, before);
            pack_oracle(root)?;
            ok(root, &["repack", "-ad"])?;
            assert_eq!(paths(root, "idx")?.len(), 1);
            assert_eq!(ids(root)?, before);
            pack_oracle(root)?;
            assert!(ok(root, &["fsck", "--full", "--strict"])?.stdout.is_empty());

            fs::write(root.join("tracked"), b"stashed\n")?;
            git(root, &["stash", "push"])?;
            git(root, &["commit", "--allow-empty", "-qm", "reflog only"])?;
            let reflog = text(git(root, &["rev-parse", "HEAD"])?)?;
            git(root, &["reset", "--hard", "HEAD^"])?;
            let old = orphan(root, "expired-object")?;
            let fresh = orphan(root, "recent-object")?;
            let old_path = loose_path(root, &old);
            make_writable(&old_path)?;
            fs::File::options()
                .write(true)
                .open(&old_path)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
            let before = ids(root)?;
            ok(root, &["gc"])?;
            assert!(!loose_path(root, &old).exists());
            assert!(loose_path(root, &fresh).exists());
            git(root, &["cat-file", "-e", &reflog])?;
            git(root, &["cat-file", "-e", "refs/stash"])?;
            assert_eq!(ids(root)?, before);
            pack_oracle(root)?;
            if refs == "reftable" {
                assert_eq!(
                    fs::read_to_string(root.join(".git/reftable/tables.list"))?
                        .lines()
                        .count(),
                    1
                );
            }
            let fsck = ok(root, &["fsck", "--strict"])?;
            let expected = git(root, &["fsck", "--strict"])?;
            let rows = |stdout: Vec<u8>| {
                String::from_utf8_lossy(&stdout)
                    .lines()
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>()
            };
            assert_eq!(rows(fsck.stdout), rows(expected.stdout), "{hash}/{refs}");
        }
    }
    Ok(())
}

#[test]
fn commit_graph_round_trip_preserves_octopus_parents_and_skewed_merge_bases() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let Some(temp) = fixture(hash, refs)? else {
                continue;
            };
            let root = temp.path();
            let base = text(git(root, &["rev-parse", "HEAD"])?)?;
            let tree = text(git(root, &["rev-parse", "HEAD^{tree}"])?)?;
            let mut tips = Vec::new();
            for branch in ["a", "b", "c", "d"] {
                let output = git_command(root)
                    .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
                    .args(["commit-tree", &tree, "-p", &base, "-m", branch])
                    .output()?;
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                tips.push(text(output)?);
            }
            let mut args = vec!["commit-tree", &tree, "-m", "octopus"];
            for tip in &tips[..3] {
                args.extend(["-p", tip]);
            }
            let octopus = text(git(root, &args)?)?;
            git(root, &["update-ref", "refs/heads/octopus", &octopus])?;
            git(root, &["update-ref", "refs/heads/side", &tips[3]])?;
            for git_writes in [false, true] {
                if git_writes {
                    git(
                        root,
                        &["commit-graph", "write", "--reachable", "--changed-paths"],
                    )?;
                } else {
                    ok(root, &["commit-graph", "write", "--reachable"])?;
                }
                git(root, &["commit-graph", "verify"])?;
                ok(root, &["commit-graph", "verify"])?;
                ok(root, &["fsck", "--strict"])?;
                support::same(root, &["merge-base", "--all", "octopus", "side"])?;
                support::same(root, &["rev-list", "--count", "octopus"])?;
            }

            let graph = root.join(".git/objects/info/commit-graph");
            let mut bytes = fs::read(&graph)?;
            bytes[0] ^= 1;
            overwrite(&graph, &bytes)?;
            assert_eq!(
                rgit(root, &["commit-graph", "verify"])?.status.code(),
                Some(1)
            );
            assert_ne!(rgit(root, &["fsck", "--strict"])?.status.code(), Some(0));
            support::same(root, &["merge-base", "--all", "octopus", "side"])?;
            // Only the deliberately damaged graph should trigger the warning.
            let args = ["rev-list", "--count", "octopus"];
            let expected = git(root, &args)?;
            let actual = ok(root, &args)?;
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(
                String::from_utf8(actual.stderr)?.trim_end(),
                "warning: malformed commit-graph header; using object history"
            );
        }
    }
    Ok(())
}

fn overwrite(path: &Path, data: &[u8]) -> Result {
    make_writable(path)?;
    fs::write(path, data)?;
    Ok(())
}

fn make_writable(path: &Path) -> Result {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(windows)]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "Windows read-only attribute"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[test]
fn fsck_reports_dangling_missing_and_corruption() -> Result {
    let temp = fixture("sha256", "files")?.ok_or("files refs")?;
    let root = temp.path();
    let orphan = orphan(root, "dangling")?;
    support::same(root, &["fsck", "--strict"])?;
    overwrite(&loose_path(root, &orphan), b"corrupt")?;
    let actual = rgit(root, &["fsck", "--strict"])?;
    let expected = git_command(root).args(["fsck", "--strict"]).output()?;
    assert_eq!(actual.status.code(), expected.status.code());
    assert!(String::from_utf8_lossy(&actual.stderr).contains(&orphan));
    fs::remove_file(loose_path(root, &orphan))?;
    let blob = text(git(root, &["rev-parse", "HEAD:tracked"])?)?;
    let loose = loose_path(root, &blob);
    fs::remove_file(loose)?;
    for options in ["--strict", "--connectivity-only"] {
        let expected = git_command(root).args(["fsck", options]).output()?;
        let actual = rgit(root, &["fsck", options])?;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert!(String::from_utf8_lossy(&actual.stdout).contains(&format!("missing blob {blob}")));
    }
    Ok(())
}

#[test]
fn clean_respects_intent_ignores_nested_repositories_and_tracked_files() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    fs::write(root.join(".gitignore"), b"*.cache\nignored/\n")?;
    git(root, &["add", ".gitignore"])?;
    fs::write(root.join("tracked"), b"modified tracked")?;
    fs::write(root.join("scratch"), b"disposable")?;
    fs::write(root.join("file.cache"), b"ignored")?;
    for directory in ["ordinary", "ignored", "nested"] {
        fs::create_dir(root.join(directory))?;
        fs::write(root.join(directory).join("leaf"), b"leaf")?;
    }
    git(&root.join("nested"), &["init"])?;
    assert!(!rgit(root, &["clean"])?.status.success());
    for args in [
        &["clean", "-n"][..],
        &["clean", "-nd"],
        &["clean", "-ndX"],
        &["clean", "-ndx"],
    ] {
        let ours = ok(root, args)?.stdout;
        let theirs = git(root, args)?.stdout;
        let lines = |bytes: Vec<u8>| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(lines(ours), lines(theirs), "{args:?}");
    }
    assert!(root.join("scratch").exists());
    ok(root, &["clean", "-fX"])?;
    assert!(!root.join("file.cache").exists());
    assert!(root.join("ignored/leaf").exists());
    ok(root, &["clean", "-fdx"])?;
    assert!(!root.join("scratch").exists());
    assert!(!root.join("ordinary").exists());
    assert!(!root.join("ignored").exists());
    assert!(root.join("nested/leaf").exists());
    assert_eq!(fs::read(root.join("tracked"))?, b"modified tracked");
    Ok(())
}

#[cfg(unix)]
#[test]
fn clean_unlinks_symlinks_and_preserves_their_targets() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("sentinel"), b"outside")?;
    std::os::unix::fs::symlink(outside.path(), temp.path().join("redirect"))?;
    ok(temp.path(), &["clean", "-fdx"])?;
    assert!(!temp.path().join("redirect").exists());
    assert_eq!(fs::read(outside.path().join("sentinel"))?, b"outside");
    Ok(())
}

#[test]
fn interrupted_maintenance_preserves_every_object_for_fresh_c_git() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let mut probe = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    probe
        .arg("-C")
        .arg(temp.path())
        .arg("gc")
        .env("RGIT_FAILPOINT", "maintenance.gc-before-repack:error");
    let result = probe.output()?;
    if result.status.success() {
        eprintln!("SKIP: build without active failpoints");
        return Ok(());
    }
    lifecycle_support::crash::expect_injected(&result, "maintenance.gc-before-repack")?;
    for hash in ["sha1", "sha256"] {
        for (point, args) in [
            (
                "maintenance.pack-before-index",
                &["repack", "-ad", "--write-midx"][..],
            ),
            (
                "maintenance.before-midx",
                &["repack", "-ad", "--write-midx"],
            ),
            ("maintenance.old-index-removed", &["repack", "-ad"]),
            ("maintenance.loose-pruned", &["gc"]),
            ("maintenance.gc-after-repack", &["gc"]),
            (
                "maintenance.graph-before-publish",
                &["commit-graph", "write", "--reachable"],
            ),
        ] {
            let temp = fixture(hash, "files")?.ok_or("files refs")?;
            let root = temp.path();
            ok(root, &["commit-graph", "write", "--reachable"])?;
            ok(root, &["repack", "-ad", "--write-midx"])?;
            fs::write(root.join("tracked"), b"after first pack\n")?;
            git(root, &["commit", "-qam", "second"])?;
            let before = ids(root)?;
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root).args(args);
            lifecycle_support::crash::with_failpoint(&mut command, &format!("{point}:abort"));
            lifecycle_support::crash::expect_abort(&command.output()?, point)?;
            assert_eq!(ids(root)?, before, "{hash}/{point}");
            pack_oracle(root)?;
            git(root, &["commit-graph", "verify"])?;
            // Remove only the stale locks owned by the crashed fixture process.
            for parent in [".git/objects", ".git/objects/pack", ".git/objects/info"] {
                for entry in fs::read_dir(root.join(parent))? {
                    let entry = entry?;
                    if entry.path().extension().is_some_and(|ext| ext == "lock") {
                        fs::remove_file(entry.path())?;
                    }
                }
            }
            ok(root, args)?;
            pack_oracle(root)?;
            assert_eq!(ids(root)?, before);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_maintenance() -> Result {
    use std::process::Command;

    fn mapped(root: &Path, phase: &str, argv: &[&[&str]], expected: &[i32]) -> Result<bool> {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let mut child = Command::new("python3");
        child.arg("-I").arg(helper).arg(root).arg(phase);
        for args in argv {
            child
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(*args);
        }
        let output = child.output()?;
        let log = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if log.contains("STATUS SKIP") {
            eprintln!("{log}");
            return Ok(false);
        }
        assert!(log.contains("STATUS PASS"), "{log}");
        let actual = log
            .lines()
            .filter_map(|line| line.strip_prefix("RESULT "))
            .map(|line| {
                line.split_ascii_whitespace()
                    .next()
                    .ok_or("missing status")?
                    .parse::<i32>()
                    .map_err(Into::into)
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(actual, expected, "{log}");
        eprintln!("{log}");
        Ok(true)
    }

    for phase in ["live", "final-unmap"] {
        for hash in ["sha1", "sha256"] {
            let temp = fixture(hash, "files")?.ok_or("files refs")?;
            let root = temp.path();
            ok(root, &["repack", "-ad"])?;
            let source = paths(root, "idx")?.pop().ok_or("missing original pack")?;
            stale_keeps::pin(&source, "fetch-pack")?;
            let abandoned = root.join(".git/objects/pack/tmp_pack_abC123");
            stale_keeps::old(&abandoned, b"temporary")?;
            fs::write(root.join("mapped"), vec![b'A'; 8192])?;
            fs::File::options()
                .write(true)
                .open(root.join("mapped"))?
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "mapped"])?;
            fs::write(root.join("scratch"), b"disposable")?;
            let before = ids(root)?;
            if !mapped(
                root,
                phase,
                &[
                    &["clean", "-fdx"],
                    &["repack", "-ad"],
                    &["gc"],
                    &["commit-graph", "write", "--reachable"],
                    &["fsck", "--strict"],
                ],
                &[0, 0, 0, 0, 0],
            )? {
                continue;
            }
            assert_eq!(fs::read(root.join("mapped"))?, vec![b'@'; 8192]);
            assert!(!root.join("scratch").exists());
            assert!(!source.with_extension("keep").exists());
            assert!(!source.exists() && !source.with_extension("pack").exists());
            assert!(!abandoned.exists());
            assert_eq!(
                git(root, &["show", "HEAD:mapped"])?.stdout,
                vec![b'A'; 8192]
            );
            assert_eq!(ids(root)?, before);
            pack_oracle(root)?;
            git(root, &["commit-graph", "verify"])?;

            let oid = orphan(root, "mapped-corruption-probe")?;
            make_writable(&loose_path(root, &oid))?;
            fs::hard_link(loose_path(root, &oid), root.join("mapped-loose"))?;
            fs::remove_file(root.join("mapped"))?;
            fs::rename(root.join("mapped-loose"), root.join("mapped"))?;
            assert!(mapped(root, phase, &[&["fsck", "--strict"]], &[1])?);
        }
    }
    Ok(())
}

#[test]
fn fsck_verifies_auxiliary_checksums_independently() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    ok(root, &["repack", "-ad", "--write-midx"])?;
    ok(root, &["commit-graph", "write", "--reachable"])?;
    let mut checks = vec![
        (root.join(".git/index"), 128),
        (root.join(".git/objects/info/commit-graph"), 16),
        (root.join(".git/objects/pack/multi-pack-index"), 1),
    ];
    checks.extend(paths(root, "idx")?.into_iter().map(|path| (path, 1)));
    for (file, expected) in checks {
        let original = fs::read(&file)?;
        let mut corrupt = original.clone();
        *corrupt.last_mut().ok_or("empty fixture")? ^= 1;
        overwrite(&file, &corrupt)?;
        let actual = rgit(root, &["fsck", "--strict"])?;
        assert_eq!(
            actual.status.code(),
            Some(expected),
            "{file:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        overwrite(&file, &original)?;
    }
    let pack = paths(root, "pack")?.pop().ok_or("pack")?;
    let mut bad_pack = fs::read(&pack)?;
    *bad_pack.last_mut().ok_or("empty pack")? ^= 1;
    overwrite(&pack, &bad_pack)?;
    let actual = rgit(root, &["fsck", "--strict"])?;
    assert_ne!(actual.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&actual.stderr).contains("pack checksum mismatch"));
    Ok(())
}

#[test]
fn repack_preserves_objects_from_independent_delta_packs() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    for i in 0..6 {
        let mut data = vec![b'x'; 128 * 1024];
        data[i * 1024] = b'0' + i as u8;
        fs::write(root.join("tracked"), data)?;
        git(root, &["commit", "-qam", &format!("version {i}")])?;
    }
    git(root, &["repack", "-ad", "--depth=20", "--window=20"])?;
    let idx = paths(root, "idx")?.pop().ok_or("packed history")?;
    let verification = text(git(
        root,
        &["verify-pack", "-v", idx.to_str().ok_or("index path")?],
    )?)?;
    assert!(verification.contains("chain length"), "{verification}");
    let before = ids(root)?;
    ok(root, &["repack", "-ad", "--write-midx"])?;
    ok(root, &["fsck", "--strict"])?;
    pack_oracle(root)?;
    assert_eq!(ids(root)?, before);
    Ok(())
}

#[test]
fn maintenance_lock_and_prefetch_preserve_reference_and_object_boundaries() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let Some(source) = fixture(hash, refs)? else {
                continue;
            };
            let Some(target) = fixture(hash, refs)? else {
                continue;
            };
            let path = target.path();
            git(source.path(), &["checkout", "-b", "incoming"])?;
            fs::write(source.path().join("tracked"), b"from remote\n")?;
            git(source.path(), &["commit", "-qam", "remote"])?;
            git(source.path(), &["tag", "remote-tag"])?;
            git(
                path,
                &[
                    "remote",
                    "add",
                    "origin",
                    source.path().to_str().ok_or("fixture path")?,
                ],
            )?;
            let cached = "refs/prefetch/remotes/origin/incoming";
            let lock = path.join(".git/objects/maintenance.lock");
            fs::write(&lock, b"foreign maintenance")?;
            let held = rgit(path, &["maintenance", "run", "--task=prefetch"])?;
            assert!(!held.status.success());
            assert_eq!(fs::read(&lock)?, b"foreign maintenance");
            assert!(
                !git_command(path)
                    .args(["show-ref", "--verify", cached])
                    .output()?
                    .status
                    .success()
            );
            fs::remove_file(lock)?;

            ok(path, &["maintenance", "run", "--task=prefetch"])?;
            assert_eq!(
                text(git(path, &["rev-parse", cached])?)?,
                text(git(source.path(), &["rev-parse", "incoming"])?)?,
            );
            assert!(!path.join(".git/FETCH_HEAD").exists());
            for absent in ["refs/remotes/origin/incoming", "refs/tags/remote-tag"] {
                assert!(
                    !git_command(path)
                        .args(["show-ref", "--verify", absent])
                        .output()?
                        .status
                        .success()
                );
            }
            git(source.path(), &["checkout", "main"])?;
            git(source.path(), &["branch", "-D", "incoming"])?;
            ok(path, &["maintenance", "run", "--task=prefetch"])?;
            assert!(
                !git_command(path)
                    .args(["show-ref", "--verify", cached])
                    .output()?
                    .status
                    .success()
            );
            git(path, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn gc_matches_git_for_partial_rules_and_disabled_global_expiry() -> Result {
    let current = "refs/remotes/origin/current";
    let moved = "refs/remotes/origin/moved";
    for backend in ["files", "reftable"] {
        for (config, expected) in [
            (
                vec![
                    "gc.reflogExpire=never",
                    "gc.refs/remotes/*.reflogExpireUnreachable=never",
                ],
                [1, 2],
            ),
            (
                vec![
                    "gc.reflogExpireUnreachable=never",
                    "gc.refs/remotes/*.reflogExpire=never",
                ],
                [1, 2],
            ),
            (
                vec![
                    "gc.reflogExpire=never",
                    "gc.reflogExpireUnreachable=never",
                    "gc.refs/remotes/*.reflogExpire=all",
                ],
                [1, 2],
            ),
            (
                vec![
                    "gc.reflogExpire=never",
                    "gc.refs/remotes/*.reflogExpire=all",
                ],
                [0, 0],
            ),
        ] {
            let mut outcomes = Vec::new();
            for native in [false, true] {
                let Some(temp) = fixture("sha1", backend)? else {
                    break;
                };
                let root = temp.path();
                let lost = text(git(root, &["commit-tree", "HEAD^{tree}", "-m", "lost"])?)?;
                for (name, id) in [(current, "HEAD"), (moved, &lost), (moved, "HEAD")] {
                    let out = git_command(root)
                        .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
                        .args(["update-ref", "--create-reflog", name, id])
                        .output()?;
                    assert!(out.status.success(), "{out:?}");
                }
                let mut args = Vec::new();
                for setting in &config {
                    args.extend(["-c", *setting]);
                }
                args.extend(["gc", "--no-detach"]);
                if native {
                    ok(root, &args)?;
                } else {
                    git(root, &args)?;
                }
                let entries = |name| text(git(root, &["reflog", "show", "--format=%H", name])?);
                outcomes.push([entries(current)?, entries(moved)?]);
            }
            if let [oracle, actual] = outcomes.as_slice() {
                assert_eq!(oracle.each_ref().map(|s| s.lines().count()), expected);
                assert_eq!(actual, oracle, "{backend} {config:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn gc_matches_git_for_overlapping_reflog_rules() -> Result {
    for backend in ["files", "reftable"] {
        for specific_first in [true, false] {
            let Some(temp) = fixture("sha1", backend)? else {
                continue;
            };
            let root = temp.path();
            let name = "refs/remotes/origin/topic";
            git(root, &["update-ref", "--create-reflog", name, "HEAD"])?;
            let narrow = "gc.refs/remotes/origin/*.reflogExpire=never";
            let broad = "gc.refs/*.reflogExpire=all";
            let (a, b) = if specific_first {
                (narrow, broad)
            } else {
                (broad, narrow)
            };
            let decision = text(git(
                root,
                &[
                    "-c",
                    a,
                    "-c",
                    b,
                    "reflog",
                    "expire",
                    "--dry-run",
                    "--verbose",
                    name,
                ],
            )?)?;
            assert_eq!(decision.starts_with("keep"), specific_first, "{decision}");
            ok(root, &["-c", a, "-c", b, "gc", "--no-detach"])?;
            let entries = text(git(root, &["reflog", "show", "--format=%H", name])?)?;
            assert_eq!(
                entries.lines().count(),
                usize::from(specific_first),
                "{backend}: {a}, {b}"
            );
        }
    }
    Ok(())
}

#[test]
fn gc_honors_reflog_expiry_overrides_for_remote_tracking_refs() -> Result {
    for backend in ["files", "reftable"] {
        let Some(temp) = fixture("sha1", backend)? else {
            continue;
        };
        let root = temp.path();
        let name = "refs/remotes/origin/topic";
        let lost = text(git(root, &["commit-tree", "HEAD^{tree}", "-m", "old tip"])?)?;
        git(root, &["update-ref", "--create-reflog", name, &lost])?;
        git(root, &["update-ref", name, "HEAD"])?;
        git(root, &["config", "gc.reflogExpire", "all"])?;
        git(root, &["config", "gc.reflogExpireUnreachable", "all"])?;
        let logs = || text(git(root, &["reflog", "show", "--format=%H", name])?);
        let before = logs()?;
        assert_eq!(before.lines().count(), 2);
        assert!(before.lines().any(|id| id == lost));
        ok(
            root,
            &[
                "-c",
                "gc.reflogExpire=never",
                "-c",
                "gc.reflogExpireUnreachable=never",
                "gc",
                "--no-detach",
            ],
        )?;
        assert_eq!(logs()?, before, "{backend}");
        ok(root, &["gc", "--no-detach"])?;
        assert!(logs()?.is_empty(), "{backend}");
    }
    Ok(())
}

#[test]
fn gc_prune_cutoff_and_maintenance_tasks_keep_objects_addressable() -> Result {
    let Some(fixture) = fixture("sha1", "files")? else {
        return Ok(());
    };
    let root = fixture.path();
    let old = orphan(root, "old unreachable")?;
    let fresh = orphan(root, "fresh unreachable")?;
    let old_path = loose_path(root, &old);
    make_writable(&old_path)?;
    fs::File::options()
        .write(true)
        .open(&old_path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
    let before = ids(root)?;
    ok(root, &["gc", "--no-prune"])?;
    assert!(old_path.is_file());
    ok(
        root,
        &[
            "gc",
            "--prune=2022-01-01",
            "--keep-largest-pack",
            "--aggressive",
            "--quiet",
        ],
    )?;
    assert!(!old_path.exists());
    assert!(loose_path(root, &fresh).is_file());
    assert_eq!(ids(root)?, before);
    assert!(root.join(".git/packed-refs").is_file());
    git(root, &["commit-graph", "verify"])?;

    ok(root, &["maintenance", "run", "--task=loose-objects"])?;
    assert!(loose_path(root, &fresh).is_file());
    ok(root, &["maintenance", "run", "--task=loose-objects"])?;
    assert!(!loose_path(root, &fresh).exists());
    ok(
        root,
        &[
            "maintenance",
            "run",
            "--task=incremental-repack",
            "--task=pack-refs",
            "--task=commit-graph",
        ],
    )?;
    assert_eq!(ids(root)?, before);
    pack_oracle(root)?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn gc_preserves_independent_reachability_roots_at_prune_cuts() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for (prune, cut) in [
                ("--prune=now", "maintenance.loose-pruned"),
                ("--prune=2.weeks.ago", "maintenance.gc-after-repack"),
            ] {
                let Some(fixture) = fixture(hash, backend)? else {
                    continue;
                };
                let root = fixture.path();
                let commit =
                    |name: &str| text(git(root, &["commit-tree", "HEAD^{tree}", "-m", name])?);
                let head = text(git(root, &["rev-parse", "HEAD"])?)?;
                let branch = commit("branch root")?;
                let tag = commit("tag root")?;
                let logged = commit("reflog root")?;
                let replaced = commit("replacement root")?;
                git(root, &["branch", "branch-root", &branch])?;
                git(root, &["tag", "-a", "tag-root", &tag, "-m", "tag object"])?;
                git(root, &["config", "gc.reflogExpire", "never"])?;
                git(root, &["config", "gc.reflogExpireUnreachable", "never"])?;
                git(
                    root,
                    &[
                        "update-ref",
                        "--create-reflog",
                        "refs/heads/logged",
                        &logged,
                    ],
                )?;
                git(root, &["update-ref", "refs/heads/logged", &head])?;
                git(
                    root,
                    &[
                        "notes",
                        "--ref=refs/notes/audit",
                        "add",
                        "-m",
                        "note root",
                        &head,
                    ],
                )?;
                fs::write(root.join("tracked"), b"stash root\n")?;
                git(root, &["stash", "push", "-m", "stash root"])?;
                git(root, &["replace", &head, &replaced])?;

                let linked = tempfile::tempdir()?;
                let linked_head = commit("detached worktree root")?;
                git(
                    root,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        linked.path().to_str().ok_or("linked path")?,
                        &linked_head,
                    ],
                )?;
                fs::write(
                    linked.path().join("index-only"),
                    b"linked worktree index root\n",
                )?;
                git(linked.path(), &["add", "index-only"])?;
                let local_ref = commit("worktree-private ref root")?;
                git(
                    linked.path(),
                    &["update-ref", "refs/worktree/audit", &local_ref],
                )?;
                let fresh = loose_path(root, &orphan(root, "fresh unreachable")?);
                let old = loose_path(root, &orphan(root, "expired unreachable")?);
                make_writable(&old)?;
                fs::File::options()
                    .write(true)
                    .open(&old)?
                    .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
                let before = ids(root)?;
                let refs = git(root, &["show-ref"])?.stdout;
                let logs = git(
                    root,
                    &["reflog", "show", "--format=%H", "refs/heads/logged"],
                )?
                .stdout;
                assert!(String::from_utf8_lossy(&logs).contains(&logged));
                let index = git(linked.path(), &["ls-files", "--stage"])?.stdout;
                let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
                child.arg("-C").arg(root).args(["gc", prune]);
                lifecycle_support::crash::with_failpoint(&mut child, &format!("{cut}:abort"));
                lifecycle_support::crash::expect_abort(&child.output()?, cut)?;
                assert!(!root.join(".git/objects/maintenance.lock").exists());
                assert!(!root.join(".git/objects/rgit-maintenance.lock").exists());
                let lock = root.join(".git/objects/pack/multi-pack-index.lock");
                if lock.exists() {
                    fs::remove_file(lock)?;
                }
                for phase in ["crash", "retry"] {
                    if phase == "retry" {
                        ok(root, &["gc", prune])?;
                    }
                    assert_eq!(ids(root)?, before, "{hash}/{backend}/{prune}/{phase}");
                    assert_eq!(git(root, &["show-ref"])?.stdout, refs);
                    assert_eq!(
                        git(
                            root,
                            &["reflog", "show", "--format=%H", "refs/heads/logged"]
                        )?
                        .stdout,
                        logs
                    );
                    assert_eq!(git(linked.path(), &["ls-files", "--stage"])?.stdout, index);
                    assert_eq!(
                        text(git(linked.path(), &["rev-parse", "HEAD"])?)?,
                        linked_head
                    );
                    assert_eq!(
                        text(git(linked.path(), &["rev-parse", "refs/worktree/audit"])?)?,
                        local_ref
                    );
                    pack_oracle(root)?;
                }
                assert!(!old.exists());
                assert_eq!(fresh.is_file(), prune == "--prune=2.weeks.ago");
                assert!(!loose_path(root, &linked_head).exists());
                if backend == "reftable" {
                    assert!(!loose_path(root, &local_ref).exists());
                }
                assert!(!root.join(".git/objects/maintenance.lock").exists());
                ok(root, &["maintenance", "run", "--task=gc"])?;
                pack_oracle(root)?;
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn files_ref_reader_crosses_pack_refs_publication() -> Result {
    use lifecycle_support::crash::Paused;
    use std::process::Command;

    for hash in ["sha1", "sha256"] {
        let Some(fixture) = fixture(hash, "files")? else {
            continue;
        };
        let root = fixture.path();
        let expected = git(root, &["show-ref"])?.stdout;
        let mut read = Command::new(env!("CARGO_BIN_EXE_rgit"));
        read.arg("-C").arg(root).arg("show-ref");
        let paused = Paused::spawn(&mut read, "inspect.refs-snapshot")?;
        ok(root, &["maintenance", "run", "--task=pack-refs"])?;
        assert!(!root.join(".git/refs/heads/main").exists());
        let actual = paused.release()?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(actual.stdout, expected);
    }
    Ok(())
}

#[test]
fn changed_paths_cross_history_budget_and_match_git_at_truncation() -> Result {
    use std::io::Write;
    use std::process::Stdio;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    // Select the same Bloom hash version on installations defaulting to v1.
    git(root, &["config", "commitGraph.changedPathsVersion", "2"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("fast-import stdin")?);
    write!(
        input,
        "blob\nmark :1\ndata 1\na\nblob\nmark :2\ndata 1\nb\n"
    )?;
    // 257 diffs of two 32k-entry trees exceed 16M cumulative rows.
    // Alternating two snapshots keeps the fixture small. The last diff
    // changes exactly 512 paths and must retain its full filter.
    for i in 0..=258 {
        writeln!(
            input,
            "commit refs/heads/main\ncommitter Test <test@example.org> {} +0000\ndata 1\nx",
            1700000000 + i
        )?;
        let count = match i {
            0 => 32_000,
            258 => 512,
            _ => 513,
        };
        // Put the changes last so the early cutoff still scans over
        // 16 million rows across these comparisons.
        for j in 32_000 - count..32_000 {
            writeln!(input, "M 100644 :{} f{j:05}", 1 + i % 2)?;
        }
        writeln!(input)?;
    }
    writeln!(input, "done")?;
    input.flush()?;
    drop(input);
    assert!(child.wait()?.success());
    let args = ["commit-graph", "write", "--reachable", "--changed-paths"];
    let graph = root.join(".git/objects/info/commit-graph");
    ok(root, &args)?;
    let actual = fs::read(&graph)?;
    git(root, &["commit-graph", "verify"])?;
    make_writable(&graph)?;
    fs::remove_file(&graph)?;
    git(root, &args)?;
    let expected = fs::read(graph)?;
    let offset = |graph: &[u8], name: &[u8]| -> Result<usize> {
        let row = graph[8..]
            .as_chunks::<12>()
            .0
            .iter()
            .take(graph[6] as usize)
            .find(|row| &row[..4] == name)
            .ok_or("missing graph chunk")?;
        Ok(u64::from_be_bytes(row[4..12].try_into()?) as usize)
    };
    let bidx = offset(&actual, b"BIDX")?;
    let data = offset(&actual, b"BDAT")?;
    let mut start = 0;
    let mut truncated = 0;
    for row in actual[bidx..data].as_chunks::<4>().0 {
        let end = u32::from_be_bytes(*row) as usize;
        let filter = &actual[data + 12 + start..data + 12 + end];
        if filter == [0xff] {
            truncated += 1;
        } else {
            assert_eq!(filter.len(), 512 * 10 / 8);
        }
        start = end;
    }
    assert_eq!(truncated, 258);
    assert_eq!(start, 258 + 640);
    assert_eq!(data, offset(&expected, b"BDAT")?);
    if expected[data..data + 4] == 1u32.to_be_bytes() {
        // Older Git ignores the v2 setting. ASCII paths hash identically,
        // so compare everything except the version word and SHA-1 trailer.
        eprintln!("Git wrote Bloom v1. Comparing all offsets and filter bytes.");
        assert!(actual[..data] == expected[..data]);
        assert!(actual[data + 4..actual.len() - 20] == expected[data + 4..expected.len() - 20]);
    } else {
        assert!(actual == expected, "commit-graph bytes differ");
    }
    Ok(())
}

#[test]
fn dense_repack_keeps_delta_bases_and_loose_objects() -> Result {
    use std::{io::Write, process::Stdio};
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("fast-import stdin")?);
    writeln!(
        input,
        "commit refs/heads/dense\ncommitter Test <test@example.org> 1700000000 +0000\ndata 1\nx"
    )?;
    let prefix = "abcdef".repeat(64);
    for i in 0..4200 {
        let body = format!("{prefix}{i}");
        writeln!(
            input,
            "M 100644 inline file{i}\ndata {}\n{body}",
            body.len()
        )?;
    }
    writeln!(input, "\ndone")?;
    input.flush()?;
    drop(input);
    assert!(child.wait()?.success());
    git(root, &["repack", "-ad", "--window=10"])?;
    // Force a second, overlapping input pack and a loose tail.
    let mut pack = git_command(root)
        .args([
            "pack-objects",
            "--revs",
            "--quiet",
            ".git/objects/pack/pack",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    pack.stdin
        .take()
        .ok_or("pack stdin")?
        .write_all(b"refs/heads/dense\n")?;
    assert!(pack.wait()?.success());
    assert!(paths(root, "idx")?.len() >= 2);
    orphan(root, "loose")?;
    let before = ids(root)?;
    ok(
        root,
        &["repack", "-ad", "--write-midx", "--write-bitmap-index"],
    )?;
    assert_eq!(paths(root, "idx")?.len(), 1);
    assert_eq!(ids(root)?, before);
    pack_oracle(root)?;
    ok(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn strict_fsck_accepts_literal_unix_tree_names() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    let dir = root.join(r"C:\literal\directory");
    fs::create_dir(&dir)?;
    fs::write(dir.join("child"), b"contents")?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "literal directory"])?;
    git(root, &["repack", "-ad"])?;
    ok(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    let args = ["fsck", "--strict", "--no-dangling"];
    let expected = git(root, &args)?;
    let actual = ok(root, &args)?;
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
    Ok(())
}

// Windows prevents renaming the open sentinel with a deny-delete handle.
#[cfg(all(debug_assertions, unix))]
#[test]
fn maintenance_gc_refuses_replaced_git_sentinel() -> Result {
    use lifecycle_support::crash::Paused;
    for cut in [
        "maintenance.gc-before-repack",
        "maintenance.before-prune",
        "maintenance.gc-after-repack",
    ] {
        let Some(repo) = fixture("sha1", "files")? else {
            continue;
        };
        let root = repo.path();
        let head = text(git(root, &["rev-parse", "HEAD"])?)?;
        let loose = loose_path(root, &head);
        assert!(loose.exists());
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .args(["maintenance", "run", "--task=gc"]);
        let paused = Paused::spawn(&mut cmd, cut)?;
        let lock = root.join(".git/objects/maintenance.lock");
        fs::rename(&lock, lock.with_extension("saved"))?;
        fs::write(&lock, b"next writer")?;
        let out = paused.release()?;
        assert!(!out.status.success(), "{cut} {out:?}");
        assert_eq!(fs::read(lock)?, b"next writer");
        if cut != "maintenance.gc-after-repack" {
            assert!(loose.exists(), "{cut} pruned a loose object");
        }
        if cut == "maintenance.gc-before-repack" {
            assert!(paths(root, "pack")?.is_empty());
        }
        assert!(root.join(".git/refs/heads/main").exists());
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

const REPACK_MIDX: &[&str] = &["repack", "-ad", "--write-midx", "--write-bitmap-index"];

#[cfg(debug_assertions)]
#[test]
fn loose_repack_revalidates_staged_bytes_after_metadata_drift() -> Result {
    use lifecycle_support::crash::Paused;

    for corrupt in [false, true] {
        let tmp = fixture("sha1", "files")?.ok_or("files refs")?;
        let root = tmp.path();
        let pack = root.join(".git/objects/pack");
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).args(REPACK_MIDX);
        let paused = Paused::spawn(&mut cmd, "maintenance.temp-pack-synced")?;
        let staged = fs::read_dir(&pack)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|e| e.file_name().to_string_lossy().starts_with(".rgit-pack-"))
            .ok_or("missing private pack")?
            .path()
            .join("pack");
        let mut bytes = fs::read(&staged)?;
        if corrupt {
            bytes[12] ^= 1;
        }
        // Exercise a changed stat observation deterministically, including
        // the same-length edit whose trailer still holds the expected hash.
        fs::write(&staged, bytes)?;
        fs::File::options()
            .write(true)
            .open(&staged)?
            .set_modified(std::time::UNIX_EPOCH)?;
        let result = paused.release()?;
        assert_eq!(result.status.success(), !corrupt, "{result:?}");
        assert_eq!(pack.join("multi-pack-index").exists(), !corrupt);
        if !corrupt {
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn loose_only_midx_repack_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(reference) = fixture(hash, backend)? else {
                continue;
            };
            let temp = fixture(hash, backend)?.ok_or("missing matching fixture")?;
            let root = temp.path();
            let before = ids(root)?;
            assert!(!before.is_empty());
            assert!(paths(root, "pack")?.is_empty());
            assert!(before.iter().all(|id| loose_path(root, id).is_file()));
            git(reference.path(), REPACK_MIDX)?;
            ok(root, REPACK_MIDX)?;
            for repo in [root, reference.path()] {
                assert_eq!(ids(repo)?, before);
                assert!(before.iter().all(|id| !loose_path(repo, id).exists()));
                assert_eq!(paths(repo, "pack")?.len(), 1);
                assert_eq!(paths(repo, "bitmap")?.len(), 1);
                assert!(repo.join(".git/objects/pack/multi-pack-index").is_file());
                pack_oracle(repo)?;
                git(repo, &["rev-list", "--test-bitmap", "HEAD"])?;
            }
            ok(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn midx_repack_crash_cuts_preserve_objects_and_publication_order() -> Result {
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    for (point, midx, bitmap, loose, old_index) in [
        ("maintenance.before-midx", false, false, true, true),
        ("maintenance.before-bitmap", true, false, true, true),
        ("maintenance.before-prune", true, true, true, true),
        ("maintenance.loose-pruned", true, true, false, true),
        ("maintenance.before-retire", true, true, false, true),
        ("maintenance.old-index-removed", true, true, false, false),
    ] {
        let temp = fixture("sha1", "files")?.ok_or("files refs")?;
        let root = temp.path();
        git(root, &["repack", "-ad"])?;
        let original = paths(root, "idx")?.pop().ok_or("missing old pack")?;
        fs::write(root.join("tracked"), b"second\n")?;
        git(root, &["commit", "-qam", "second"])?;
        let before = ids(root)?;
        let inputs: Vec<_> = before
            .iter()
            .map(|id| loose_path(root, id))
            .filter(|path| path.is_file())
            .collect();
        assert!(!inputs.is_empty());
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).args(REPACK_MIDX);
        with_failpoint(&mut cmd, &format!("{point}:abort"));
        expect_abort(&cmd.output()?, point)?;
        assert_eq!(ids(root)?, before, "{point}");
        assert_eq!(original.exists(), old_index, "{point}");
        assert_eq!(paths(root, "pack")?.len(), 2, "{point}");
        assert_eq!(
            root.join(".git/objects/pack/multi-pack-index").exists(),
            midx,
            "{point}"
        );
        assert_eq!(!paths(root, "bitmap")?.is_empty(), bitmap, "{point}");
        assert_eq!(inputs.iter().all(|p| p.exists()), loose, "{point}");
        if point == "maintenance.before-retire" || !old_index {
            assert!(inputs.iter().all(|p| !p.exists()));
        }
        pack_oracle(root)?;
        if bitmap {
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        }
    }
    Ok(())
}

/// Kill the process after an unlink that no directory sync covers, then also
/// restore that file, as a power cut may.
#[cfg(debug_assertions)]
#[test]
fn crash_cuts_inside_a_loose_shard_recover() -> Result {
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    let cases: [(&str, &[&str]); 4] = [
        ("maintenance.loose-pruned", REPACK_MIDX),
        ("maintenance.loose-pruned", &["repack", "--cruft", "-d"]),
        ("prune-packed.after-unlink", &["prune-packed"]),
        ("prune.after-unlink", &["prune", "--expire=now"]),
    ];
    for (point, args) in cases {
        for restore in [false, true] {
            let context = format!("{point} {args:?} restore={restore}");
            let temp = fixture("sha1", "files")?.ok_or("files refs")?;
            let root = temp.path();
            git(root, &["repack", "-a"])?;
            orphan(root, "orphan")?;
            let before = ids(root)?;
            let loose: Vec<_> = before
                .iter()
                .map(|id| loose_path(root, id))
                .filter(|path| path.is_file())
                .map(|path| fs::read(&path).map(|bytes| (path, bytes)))
                .collect::<std::result::Result<_, _>>()?;
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(root).args(args);
            with_failpoint(&mut cmd, &format!("{point}:abort"));
            expect_abort(&cmd.output()?, point)?;
            let gone: Vec<_> = loose.iter().filter(|(path, _)| !path.exists()).collect();
            assert_eq!(gone.len(), 1, "{context}");
            if restore {
                fs::write(&gone[0].0, &gone[0].1)?;
            }
            if restore || args[0] != "prune" {
                assert_eq!(ids(root)?, before, "{context}");
            }
            git(root, &["fsck", "--strict", "--full"])?;
            for dir in [".git/objects", ".git/objects/pack"] {
                for entry in fs::read_dir(root.join(dir))? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "lock") {
                        fs::remove_file(path)?;
                    }
                }
            }
            ok(root, args)?;
            git(root, &["fsck", "--strict", "--full"])?;
            assert_eq!(ids(root)? == before, args[0] != "prune", "{context}");
            assert_eq!(
                loose.iter().any(|(path, _)| path.exists()),
                args[0] == "prune" || args[0] == "prune-packed",
                "{context}"
            );
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn midx_repack_protects_matching_and_concurrent_pack_identities() -> Result {
    use lifecycle_support::crash::Paused;
    let tmp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = tmp.path();
    let head = text(git(root, &["rev-parse", "HEAD"])?)?;
    let loose = loose_path(root, &head);
    let bytes = fs::read(&loose)?;
    ok(root, REPACK_MIDX)?;
    let original = paths(root, "idx")?.pop().ok_or("missing pack")?;
    // Force generation even though the output has the original identity.
    fs::create_dir_all(loose.parent().ok_or("fanout")?)?;
    fs::write(&loose, bytes)?;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root).args(REPACK_MIDX);
    let paused = Paused::spawn(&mut cmd, "maintenance.temp-pack-synced")?;
    let other = fixture("sha1", "files")?.ok_or("files refs")?;
    fs::write(other.path().join("tracked"), b"independent\n")?;
    git(other.path(), &["commit", "-qam", "external"])?;
    git(other.path(), &["repack", "-ad"])?;
    let external = paths(other.path(), "idx")?.pop().ok_or("external pack")?;
    let added = original.with_file_name(external.file_name().ok_or("index")?);
    assert_ne!(original, added);
    for ext in ["pack", "idx"] {
        fs::copy(external.with_extension(ext), added.with_extension(ext))?;
    }
    let result = paused.release()?;
    assert!(result.status.success(), "{result:?}");
    assert!(!loose.exists());
    let midx = fs::read(root.join(".git/objects/pack/multi-pack-index"))?;
    for (path, included) in [(original, true), (added, false)] {
        assert!(path.is_file() && path.with_extension("pack").is_file());
        let name = path.file_name().ok_or("index")?.as_encoded_bytes();
        assert_eq!(midx.windows(name.len()).any(|w| w == name), included);
    }
    pack_oracle(root)?;
    git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
    Ok(())
}

#[test]
fn strict_fsck_repeated_targets_and_historical_warnings_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = fixture(hash, "files")?.ok_or("files refs")?;
        let root = temp.path();
        let blob = text(git(root, &["rev-parse", "HEAD:tracked"])?)?;
        let id = rgit_core::ObjectId::from_hex(blob.as_bytes())?;
        let mut tree = Vec::new();
        for i in 0..4096 {
            tree.extend_from_slice(format!("100664 file-{i:04}\0").as_bytes());
            tree.extend_from_slice(id.as_bytes());
        }
        fs::write(root.join("wide"), tree)?;
        let tree = text(git(
            root,
            &["hash-object", "-w", "-t", "tree", "--literally", "wide"],
        )?)?;
        fs::write(
            root.join("tag"),
            format!("object {tree}\ntype tree\ntag historic\n\nold\n"),
        )?;
        let tag = text(git(
            root,
            &["hash-object", "-w", "-t", "tag", "--literally", "tag"],
        )?)?;
        git(root, &["update-ref", "refs/tags/historic", &tag])?;
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-ad"])?;
            }
            let args = ["fsck", "--strict", "--no-dangling"];
            let expected = git(root, &args)?;
            let actual = ok(root, &args)?;
            let lines = |out: &Output| {
                let mut warnings: Vec<_> = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .map(str::to_owned)
                    .collect();
                warnings.sort();
                warnings
            };
            let warnings = lines(&expected);
            assert!(
                warnings
                    .iter()
                    .any(|line| line.contains("missingTaggerEntry"))
            );
            assert!(warnings.iter().any(|line| line.contains("badFilemode")));
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(lines(&actual), warnings);
            assert!(!root.join(".git/rgit-apfs-gen").exists());
        }
    }
    Ok(())
}

#[test]
fn wide_tree_bitmap_and_quarantined_fetch_preserve_closure() -> Result {
    let temp = fixture("sha1", "files")?.ok_or("files refs")?;
    let root = temp.path();
    for i in 0..64 {
        let dir = root.join(format!("dir-{i:02}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("shared"), b"same subtree\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "wide tree"])?;
    git(root, &["repack", "-ad"])?;
    git(root, &["config", "pack.useBitmaps", "false"])?;
    let destination = tempfile::tempdir()?;
    git(
        destination.path(),
        &["init", "-qb", "main", "--object-format=sha1"],
    )?;
    ok(
        destination.path(),
        &[
            "fetch",
            root.to_str().ok_or("fixture path")?,
            "refs/heads/main:refs/remotes/source/main",
        ],
    )?;
    assert_eq!(ids(root)?, ids(destination.path())?);
    git(destination.path(), &["fsck", "--strict"])?;
    git(root, &["config", "pack.useBitmaps", "true"])?;
    ok(root, &["repack", "-ad", "--write-bitmap-index"])?;
    assert_eq!(paths(root, "bitmap")?.len(), 1);
    let args = [
        "rev-list",
        "--use-bitmap-index",
        "--count",
        "--objects",
        "HEAD",
    ];
    assert_eq!(text(git(root, &args)?)?, ids(root)?.len().to_string());
    support::same(root, &args)?;
    Ok(())
}

#[cfg(any(unix, windows))]
mod stale_keeps;
