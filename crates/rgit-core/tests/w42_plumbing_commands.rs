//! PWR-776 [W42-1]: Core library tests for `replay_commits`, `last_modified`,
//! `prune_packed`, `parse_pack_index`, `tar_commit_id`, and `unpack-file`.

use std::fs;
use std::path::Path;

use rgit_core::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    archive::ArchiveFormat,
    last_modified::LastModifiedOptions,
    plumbing::{parse_pack_index, tar_commit_id, write_unpack_file},
    replay::{ReplayOptions, ReplayOutcome, ReplayRefAction, ReplayTarget},
    store::HashKind,
    write::Signature,
};
use tempfile::tempdir;

use crate::common::{Result, fsck, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init_repo(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let out = git_command(root)
        .args([
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])
        .output()?;
    if !out.status.success() {
        if std::env::var_os("CI").is_none()
            && backend == "reftable"
            && String::from_utf8_lossy(&out.stderr).contains("unknown option")
        {
            eprintln!("SKIP {hash}/{backend}: system git lacks reftable");
            return Ok(false);
        }
        return Err(format!("git init {hash}/{backend}: {out:?}").into());
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn commit(root: &Path, files: &[(&str, &[u8])], msg: &str) -> Result<String> {
    for (name, data) in files {
        let p = root.join(name);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, data)?;
        git(root, &["add", name])?;
    }
    git(root, &["commit", "-q", "-m", msg])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

#[test]
fn replay_commits_bare_onto_contained_advance_and_conflict() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let dir = tempdir()?;
            let work = dir.path().join("work");
            fs::create_dir_all(&work)?;
            if !init_repo(&work, hash, backend)? {
                continue;
            }
            let base = commit(&work, &[("base.txt", b"base\n")], "base")?;

            git(&work, &["checkout", "-q", "-b", "topic"])?;
            let t1 = commit(&work, &[("t1.txt", b"one\n")], "topic 1")?;
            git(&work, &["branch", "mid"])?;
            let t2 = commit(&work, &[("t2.txt", b"two\n")], "topic 2")?;

            git(&work, &["checkout", "-q", "-b", "conflict", &base])?;
            commit(&work, &[("main.txt", b"conflict-side\n")], "conflict")?;

            git(&work, &["checkout", "-q", "main"])?;
            let main1 = commit(&work, &[("main.txt", b"main-side\n")], "main 1")?;

            // Clone to a bare repo to verify zero-worktree bare-safe replay.
            let bare = dir.path().join("bare.git");
            git(
                dir.path(),
                &[
                    "clone",
                    "--bare",
                    "-q",
                    work.to_str().ok_or("utf8")?,
                    bare.to_str().ok_or("utf8")?,
                ],
            )?;

            let repo = Repository::discover_scripting(&bare)?;
            let committer = Some(Signature {
                name: b"Replayer".to_vec(),
                email: b"replayer@example.invalid".to_vec(),
                seconds: 1_700_000_500,
                offset_minutes: 0,
            });

            // 1) Print mode with --contained does not mutate refs.
            let outcome = repo.replay_commits(&ReplayOptions {
                target: ReplayTarget::Onto(b"main".to_vec()),
                contained: true,
                ref_action: ReplayRefAction::Print,
                ranges: vec![format!("{base}..topic").into_bytes()],
                committer: committer.clone(),
            })?;
            let ReplayOutcome::Clean(updates) = outcome else {
                panic!("expected clean replay");
            };
            assert_eq!(updates.len(), 2);
            assert_eq!(updates[0].name, b"refs/heads/mid");
            assert_eq!(updates[0].old_id.to_string(), t1);
            assert_eq!(updates[1].name, b"refs/heads/topic");
            assert_eq!(updates[1].old_id.to_string(), t2);
            // Refs unchanged after Print mode.
            assert_eq!(
                String::from_utf8(git(&bare, &["rev-parse", "refs/heads/topic"])?.stdout)?.trim(),
                t2
            );

            // 2) Conflict exits Conflict without mutating refs.
            let conflict_out = repo.replay_commits(&ReplayOptions {
                target: ReplayTarget::Onto(b"main".to_vec()),
                contained: false,
                ref_action: ReplayRefAction::Update,
                ranges: vec![format!("{base}..conflict").into_bytes()],
                committer: committer.clone(),
            })?;
            assert_eq!(conflict_out, ReplayOutcome::Conflict);
            assert_eq!(
                String::from_utf8(git(&bare, &["rev-parse", "refs/heads/main"])?.stdout)?.trim(),
                main1
            );

            // 3) Update mode with --contained atomically publishes both refs.
            let updated = repo.replay_commits(&ReplayOptions {
                target: ReplayTarget::Onto(b"main".to_vec()),
                contained: true,
                ref_action: ReplayRefAction::Update,
                ranges: vec![format!("{base}..topic").into_bytes()],
                committer: committer.clone(),
            })?;
            let ReplayOutcome::Clean(published) = updated else {
                panic!("expected clean update");
            };
            assert_eq!(published, updates);
            assert_eq!(
                String::from_utf8(git(&bare, &["rev-parse", "refs/heads/mid"])?.stdout)?.trim(),
                published[0].new_id.to_string()
            );
            assert_eq!(
                String::from_utf8(git(&bare, &["rev-parse", "refs/heads/topic"])?.stdout)?.trim(),
                published[1].new_id.to_string()
            );

            // 4) --advance moves only the target branch.
            let adv = repo.replay_commits(&ReplayOptions {
                target: ReplayTarget::Advance(b"main".to_vec()),
                contained: false,
                ref_action: ReplayRefAction::Update,
                ranges: vec![format!("{main1}..topic").into_bytes()],
                committer,
            })?;
            let ReplayOutcome::Clean(adv_updates) = adv else {
                panic!("expected clean advance");
            };
            assert_eq!(adv_updates.len(), 1);
            assert_eq!(adv_updates[0].name, b"refs/heads/main");
            assert_eq!(adv_updates[0].new_id, published[1].new_id);
            fsck(&bare)?;
        }
    }
    Ok(())
}

#[test]
fn last_modified_resolves_paths_merges_depths_and_boundaries() -> Result {
    let dir = tempdir()?;
    let root = dir.path();
    assert!(init_repo(root, "sha1", "files")?);

    let c1 = commit(
        root,
        &[
            ("a.txt", b"a1\n"),
            ("dir/b.txt", b"b1\n"),
            ("dir/sub/c.txt", b"c1\n"),
        ],
        "c1",
    )?;
    let c2 = commit(root, &[("dir/b.txt", b"b2\n")], "c2")?;

    let repo = Repository::discover_scripting(root)?;

    // Top-level (non-recursive): `dir` modified in c2, `a.txt` in c1.
    let top = repo.last_modified(&LastModifiedOptions::default())?;
    let top_map: std::collections::BTreeMap<Vec<u8>, String> = top
        .into_iter()
        .map(|e| (e.path, e.commit.to_string()))
        .collect();
    assert_eq!(top_map.get(b"dir".as_slice()), Some(&c2));
    assert_eq!(top_map.get(b"a.txt".as_slice()), Some(&c1));
    assert_eq!(top_map.len(), 2);

    // Recursive with --show-trees.
    let rec = repo.last_modified(&LastModifiedOptions {
        recursive: true,
        show_trees: true,
        ..LastModifiedOptions::default()
    })?;
    let rec_map: std::collections::BTreeMap<Vec<u8>, String> = rec
        .into_iter()
        .map(|e| (e.path, e.commit.to_string()))
        .collect();
    assert_eq!(rec_map.get(b"dir".as_slice()), Some(&c2));
    assert_eq!(rec_map.get(b"dir/b.txt".as_slice()), Some(&c2));
    assert_eq!(rec_map.get(b"dir/sub".as_slice()), Some(&c1));
    assert_eq!(rec_map.get(b"dir/sub/c.txt".as_slice()), Some(&c1));
    assert_eq!(rec_map.get(b"a.txt".as_slice()), Some(&c1));

    // Bounded range marks unmodified entry with boundary=true.
    let ranged = repo.last_modified(&LastModifiedOptions {
        revisions: vec![format!("{c1}..HEAD").into_bytes()],
        ..LastModifiedOptions::default()
    })?;
    let a_entry = ranged
        .iter()
        .find(|e| e.path == b"a.txt")
        .ok_or("missing a.txt")?;
    assert!(a_entry.boundary);
    assert_eq!(a_entry.commit.to_string(), c1);
    let dir_entry = ranged
        .iter()
        .find(|e| e.path == b"dir")
        .ok_or("missing dir")?;
    assert!(!dir_entry.boundary);
    assert_eq!(dir_entry.commit.to_string(), c2);

    Ok(())
}

#[test]
fn parse_pack_index_validates_bounds_checksums_and_large_offsets() -> Result {
    for (hash_name, kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init_repo(root, hash_name, "files")?);
        commit(root, &[("x.txt", b"hello\n")], "init")?;
        git(root, &["repack", "-a", "-q"])?;

        let pack_dir = root.join(".git/objects/pack");
        let idx_path = fs::read_dir(&pack_dir)?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "idx"))
            .ok_or("missing .idx")?;
        let raw = fs::read(&idx_path)?;

        let entries = parse_pack_index(&raw, kind)?;
        assert!(!entries.is_empty());

        // Corrupted checksum must fail.
        let mut corrupted = raw.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        assert!(parse_pack_index(&corrupted, kind).is_err());

        // Truncated input must fail cleanly without panicking.
        assert!(parse_pack_index(&raw[..64], kind).is_err());
        assert!(parse_pack_index(b"", kind).is_err());
    }

    // Synthetic v2 .idx with a 64-bit large offset (> 2 GiB).
    let kind = HashKind::Sha1;
    let oid = ObjectId::from_hex(b"0123456789abcdef0123456789abcdef01234567")?;
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\xfftOc");
    raw.extend_from_slice(&2u32.to_be_bytes());
    for byte in 0u8..=255 {
        let count: u32 = if byte >= 0x01 { 1 } else { 0 };
        raw.extend_from_slice(&count.to_be_bytes());
    }
    raw.extend_from_slice(oid.as_bytes());
    raw.extend_from_slice(&0xdead_beefu32.to_be_bytes()); // crc32
    raw.extend_from_slice(&0x8000_0000u32.to_be_bytes()); // large offset index 0
    raw.extend_from_slice(&0x0000_0001_2345_6789u64.to_be_bytes()); // 64-bit offset
    raw.extend_from_slice(&[0x11u8; 20]); // pack checksum
    raw.extend_from_slice(&[0u8; 20]); // invalid idx checksum
    assert!(parse_pack_index(&raw, kind).is_err());

    Ok(())
}

#[test]
fn tar_commit_id_and_unpack_file_and_prune_packed_core() -> Result {
    for hash in HASHES {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init_repo(root, hash, "files")?);
        let head = commit(root, &[("hello.txt", b"hello world\n")], "hello")?;
        let repo = Repository::discover_scripting(root)?;

        // tar_commit_id round-trips with rgit archive.
        let tar = repo.archive(BStr::new(b"HEAD"), b"", &[], ArchiveFormat::Tar)?;
        let extracted = tar_commit_id(&tar).ok_or("missing commit id in tar")?;
        assert_eq!(extracted.to_string(), head);

        // Tree archive has no commit id.
        let tree_tar = repo.archive(BStr::new(b"HEAD^{tree}"), b"", &[], ArchiveFormat::Tar)?;
        assert_eq!(tar_commit_id(&tree_tar), None);
        assert_eq!(tar_commit_id(b"not a tar"), None);

        // read_blob & write_unpack_file.
        let blob_bytes = repo.read_blob(BStr::new(b"HEAD:hello.txt"))?;
        assert_eq!(blob_bytes, b"hello world\n");
        assert!(matches!(
            repo.read_blob(BStr::new(b"HEAD")),
            Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual: ObjectKind::Commit
            })
        ));
        let out_dir = tempdir()?;
        let f1 = write_unpack_file(out_dir.path(), &blob_bytes)?;
        let f2 = write_unpack_file(out_dir.path(), &blob_bytes)?;
        assert!(f1.starts_with(".merge_file_"));
        assert_eq!(f1.len(), ".merge_file_".len() + 6);
        assert_ne!(f1, f2);
        assert_eq!(fs::read(out_dir.path().join(&f1))?, b"hello world\n");

        // prune_packed: repack without -d leaves loose objects in place.
        git(root, &["repack", "-a", "-q"])?;
        let dry = repo.prune_packed(true)?;
        assert!(!dry.removed.is_empty());
        // Dry-run kept loose objects intact.
        for rel in &dry.paths {
            let rel_str = std::str::from_utf8(rel)?;
            assert!(root.join(".git/objects").join(rel_str).exists());
        }
        // Write a new unpacked loose blob that must survive prune_packed.
        let unpacked_id = rgit_core::plumbing::hash_input(
            Some(&repo),
            ObjectKind::Blob,
            b"unpacked-only\n",
            true,
        )?;
        let pruned = repo.prune_packed(false)?;
        assert_eq!(pruned.removed, dry.removed);
        assert!(!pruned.removed.contains(&unpacked_id));
        for rel in &pruned.paths {
            let rel_str = std::str::from_utf8(rel)?;
            assert!(!root.join(".git/objects").join(rel_str).exists());
        }
        // Unpacked loose object is still readable.
        assert_eq!(
            repo.read_blob(BStr::new(unpacked_id.to_string().as_bytes()))?,
            b"unpacked-only\n"
        );
        fsck(root)?;
    }
    Ok(())
}
