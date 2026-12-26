//! Seeded MBT, DST (including failpoint crash cuts), and controlled n/2n/4n
//! scaling audit for frontier `have_closure_for_wants`, explicit-pull scoping,
//! and incremental shallow local fetch/pull/push.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Stdio,
};

use rgit_core::{
    ObjectId,
    transport::{
        self, CloneOptions, FetchOptions, Options, PullPolicy, PushOptions, PushRef, ShallowCut,
        TransportRepository, have_closure_counters, reset_have_closure_counters,
        reset_validation_counters, validation_counters,
    },
    write::{CommitRequest, RefFormat, Signature},
};

use crate::common::{Result, git, git_command};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn i64_range(&mut self, low: i64, high: i64) -> i64 {
        let span = (high - low) as u64;
        low + (self.next_u64() % span) as i64
    }
}

fn sig(seconds: i64) -> Signature {
    Signature {
        name: b"AuditTest".to_vec(),
        email: b"audit@example.invalid".to_vec(),
        seconds,
        offset_minutes: 0,
    }
}

fn commit_req(msg: &str, seconds: i64) -> CommitRequest {
    CommitRequest {
        message: format!("{msg}\n").into_bytes(),
        author: sig(seconds),
        committer: sig(seconds),
        allow_empty: false,
    }
}

fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    let out = git(repo, &["rev-parse", rev])?;
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn fsck_strict_full(repo: &Path) -> Result {
    git(repo, &["fsck", "--strict", "--full", "--no-progress"])?;
    Ok(())
}

fn init_git(root: &Path, name: &str, hash: &str) -> Result<PathBuf> {
    let dir = root.join(name);
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            name,
        ],
    )?;
    git(&dir, &["config", "gc.auto", "0"])?;
    git(&dir, &["config", "maintenance.auto", "false"])?;
    Ok(dir)
}

fn commit_at(repo: &Path, msg: &str, ts: i64, allow_empty: bool) -> Result<String> {
    let date = format!("{ts} +0000");
    let mut cmd = git_command(repo);
    cmd.args(["commit", "-q", "-m", msg]);
    if allow_empty {
        cmd.arg("--allow-empty");
    }
    let out = cmd
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()?;
    assert!(
        out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    rev_parse(repo, "HEAD")
}

fn pack_idx_oids(idx_path: &Path, oid_len: usize) -> Result<Vec<Vec<u8>>> {
    let bytes = fs::read(idx_path)?;
    assert!(bytes.len() >= 1032 && &bytes[0..8] == b"\xfftOc\0\0\0\x02");
    let count = u32::from_be_bytes(bytes[1028..1032].try_into()?) as usize;
    let start = 1032;
    let end = start + count * oid_len;
    assert!(bytes.len() >= end);
    let mut oids = Vec::with_capacity(count);
    for chunk in bytes[start..end].chunks_exact(oid_len) {
        oids.push(chunk.to_vec());
    }
    Ok(oids)
}

fn pack_indexes(repo: &Path) -> Result<BTreeSet<PathBuf>> {
    let pack_dir = repo.join(".git/objects/pack");
    if !pack_dir.exists() {
        return Ok(BTreeSet::new());
    }
    let mut out = BTreeSet::new();
    for entry in fs::read_dir(&pack_dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "idx") {
            out.insert(path);
        }
    }
    Ok(out)
}

fn new_pack_stats(
    repo: &Path,
    before: &BTreeSet<PathBuf>,
    known: &BTreeSet<Vec<u8>>,
    oid_len: usize,
) -> Result<(usize, usize, u64)> {
    let after = pack_indexes(repo)?;
    let mut total = 0usize;
    let mut overlap = 0usize;
    let mut bytes = 0u64;
    for path in after.difference(before) {
        for oid in pack_idx_oids(path, oid_len)? {
            total += 1;
            if known.contains(&oid) {
                overlap += 1;
            }
        }
        let pack_path = path.with_extension("pack");
        if pack_path.exists() {
            bytes += fs::metadata(&pack_path)?.len();
        }
    }
    Ok((total, overlap, bytes))
}

fn all_known_oids(repo: &Path, oid_len: usize) -> Result<BTreeSet<Vec<u8>>> {
    let mut known = BTreeSet::new();
    for idx in pack_indexes(repo)? {
        known.extend(pack_idx_oids(&idx, oid_len)?);
    }
    Ok(known)
}

fn has_locks_or_quarantines(git_dir: &Path) -> Result<(usize, usize)> {
    let mut locks = 0;
    let mut quarantines = 0;
    let mut stack = vec![git_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".rgit-quarantine-") {
                quarantines += 1;
            }
            if name.ends_with(".lock") {
                locks += 1;
            }
            if entry.file_type()?.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok((locks, quarantines))
}

fn shallow_clone(source: &Path, dest: &Path, depth: u32, bare: bool) -> Result {
    transport::clone_with(
        source.as_os_str().as_encoded_bytes(),
        dest,
        CloneOptions {
            bare,
            checkout: !bare,
            no_hardlinks: false,
            depth: NonZeroU32::new(depth),
            cut: ShallowCut::default(),
            single_branch: true,
            branch: None,
            filter: None,
            bundle_uri: None,
            ref_format: RefFormat::Files,
            references: &[],
            dissociate: false,
        },
        &Options::default(),
    )?;
    Ok(())
}

/// Seeded MBT over randomized multi-branch / shallow / annotated-tag /
/// nested-tree / rename / gitlink / clock-skew histories (SHA-1 & SHA-256).
///
/// Proves:
/// 1. Every receiver passes `git fsck --strict --full` after EVERY fetch/pull/push.
/// 2. Incremental local pulls with unchanged shallow boundaries transfer O(new_objects)
///    records with 0 already-packed duplicates and 0 existing blob rehashes.
/// 3. Unchanged historical subtrees are never redundantly re-sent.
#[test]
fn mbt_have_closure_and_shallow_local_transfer_oracle() -> Result {
    let steps: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);

    for (seed_offset, (hash, oid_len)) in [("sha1", 20usize), ("sha256", 32usize)]
        .into_iter()
        .enumerate()
    {
        let mut rng = SplitMix64(0x5A11_0005_2026_0001u64 ^ (seed_offset as u64 * 0x9E37_79B9));
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let server = init_git(root, "server", hash)?;

        // Seed 3 fixed historical subtrees with 24 files that remain untouched
        // so any regression that re-sends historical subtrees is caught loudly.
        for b in 0..3 {
            for f in 0..8 {
                let p = server.join(format!("hist/b{b}/keep_{f:02}.txt"));
                fs::create_dir_all(p.parent().ok_or("parent")?)?;
                fs::write(&p, format!("historical-{b}-{f}\n"))?;
            }
        }
        fs::create_dir_all(server.join("work/sub"))?;
        fs::write(server.join("work/sub/a.txt"), b"init-a\n")?;
        fs::write(server.join("work/sub/b.txt"), b"init-b\n")?;
        git(&server, &["add", "."])?;
        let mut history = vec![commit_at(&server, "root", 1_700_000_000, false)?];
        let unchanged_hist_tree = ObjectId::from_hex(rev_parse(&server, "HEAD:hist")?.as_bytes())?
            .as_bytes()
            .to_vec();

        // Build 6 initial commits so shallow cuts have room.
        for i in 1..=6 {
            fs::write(server.join("work/sub/a.txt"), format!("seed-{i}\n"))?;
            git(&server, &["add", "work/sub/a.txt"])?;
            history.push(commit_at(
                &server,
                &format!("seed-{i}"),
                1_700_000_000 + i * 100,
                false,
            )?);
        }
        git(&server, &["repack", "-adq"])?;

        // Receiver 1: real shallow clone (depth=3).
        let rx_shallow = root.join("rx-shallow");
        shallow_clone(&server, &rx_shallow, 3, false)?;
        git(&rx_shallow, &["repack", "-adq"])?;

        // Receiver 2: Track A style receiver-only boundary (complete history + .git/shallow).
        let rx_boundary = root.join("rx-boundary");
        transport::clone(
            server.as_os_str().as_encoded_bytes(),
            &rx_boundary,
            false,
            true,
            &Options::default(),
        )?;
        git(&rx_boundary, &["repack", "-adq"])?;
        fs::write(
            rx_boundary.join(".git/shallow"),
            format!("{}\n", history[3]),
        )?;

        // Receiver 3: shallow bare push target (depth=3).
        let rx_push_bare = root.join("rx-push-bare");
        shallow_clone(&server, &rx_push_bare, 3, true)?;

        let mut branches: BTreeMap<String, String> =
            BTreeMap::from([("main".to_owned(), history[6].clone())]);
        let mut tag_counter = 0usize;
        let mut main_commits_since_shallow_pull = 0usize;
        let mut main_commits_since_boundary_pull = 0usize;
        let mut copies_since_shallow_pull = 0usize;
        let mut copies_since_boundary_pull = 0usize;

        for step in 0..steps {
            // Deliberately inject clock skew around a moving base timestamp.
            let ts = 1_700_010_000 + (step as i64) * 50 + rng.i64_range(-2000, 2000);
            let op = rng.usize(7);

            let label = format!("{hash} step={step} op={op}");
            match op {
                // 0: Normal nested edit on main + fast-forward pull on both shallow receivers.
                0 => {
                    git(&server, &["checkout", "-q", "main"])?;
                    let target = if rng.usize(2) == 0 {
                        "work/sub/a.txt"
                    } else {
                        "work/sub/b.txt"
                    };
                    fs::write(server.join(target), format!("edit-{step}-{ts}\n"))?;
                    git(&server, &["add", target])?;
                    let new_tip = commit_at(&server, &format!("edit-{step}"), ts, false)?;
                    branches.insert("main".to_owned(), new_tip.clone());
                    main_commits_since_shallow_pull += 1;
                    main_commits_since_boundary_pull += 1;

                    for (rx_name, rx, commits_behind, copies_behind) in [
                        (
                            "shallow",
                            &rx_shallow,
                            main_commits_since_shallow_pull,
                            copies_since_shallow_pull,
                        ),
                        (
                            "boundary",
                            &rx_boundary,
                            main_commits_since_boundary_pull,
                            copies_since_boundary_pull,
                        ),
                    ] {
                        let known = all_known_oids(rx, oid_len)?;
                        let before = pack_indexes(rx)?;
                        let repo = TransportRepository::discover(rx)?;
                        reset_validation_counters();
                        transport::pull(
                            &repo,
                            Some(b"origin"),
                            Some(b"main"),
                            PullPolicy::FastForwardOnly,
                            &commit_req("mbt-pull", ts + 10),
                            &Options::default(),
                        )?;
                        let vc = validation_counters();
                        let (new_recs, overlap, _) = new_pack_stats(rx, &before, &known, oid_len)?;
                        assert_eq!(rev_parse(rx, "HEAD")?, new_tip, "{label} {rx_name}");
                        let max_recs = commits_behind * 6 + copies_behind * 12 + 6;
                        assert!(
                            new_recs <= max_recs,
                            "{label} {rx_name}: expected <= {max_recs} pack records for {commits_behind} commits, got {new_recs} (overlap={overlap})"
                        );
                        if copies_behind == 0 {
                            assert_eq!(overlap, 0, "{label} {rx_name}: already-packed overlap");
                        }
                        // Unchanged historical blobs (24 in `hist/`) must never be rehashed;
                        // pure linear edits without intervening copies or cross-boundary
                        // merges must perform zero existing-blob checks.
                        if copies_behind == 0 {
                            assert_eq!(
                                vc.existing_blob_checks, 0,
                                "{label} {rx_name}: linear edit rehashed {} blobs",
                                vc.existing_blob_checks
                            );
                        } else {
                            assert!(
                                vc.existing_blob_checks < 24,
                                "{label} {rx_name}: rehashed {} blobs (touched unchanged hist/ blobs!)",
                                vc.existing_blob_checks
                            );
                        }
                        // Verify historical subtree OID was NOT re-sent in the new pack.
                        for idx in pack_indexes(rx)?.difference(&before) {
                            let oids = pack_idx_oids(idx, oid_len)?;
                            assert!(
                                !oids.contains(&unchanged_hist_tree),
                                "{label} {rx_name}: re-sent unchanged historical subtree!"
                            );
                        }
                        fsck_strict_full(rx)?;
                    }
                    main_commits_since_shallow_pull = 0;
                    main_commits_since_boundary_pull = 0;
                    copies_since_shallow_pull = 0;
                    copies_since_boundary_pull = 0;
                }
                // 1: Same-directory copy (must deduplicate with 0 overlap!),
                //    cross-directory copy from unchanged subtree (<=1 overlap), or empty commit.
                1 => {
                    git(&server, &["checkout", "-q", "main"])?;
                    let mode = rng.usize(3);
                    let (new_tip, allowed_overlap) = match mode {
                        0 => (
                            commit_at(&server, &format!("empty-{step}"), ts, true)?,
                            0usize,
                        ),
                        1 => {
                            let data = fs::read(server.join("work/sub/a.txt"))?;
                            let copy_path = format!("work/sub/copy_{step}.txt");
                            fs::write(server.join(&copy_path), &data)?;
                            git(&server, &["add", &copy_path])?;
                            copies_since_boundary_pull += 1;
                            (
                                commit_at(&server, &format!("same-dir-copy-{step}"), ts, false)?,
                                0usize,
                            )
                        }
                        _ => {
                            let data = fs::read(server.join("work/sub/a.txt"))?;
                            let copy_path = format!("work/copy_{step}.txt");
                            fs::write(server.join(&copy_path), &data)?;
                            git(&server, &["add", &copy_path])?;
                            copies_since_boundary_pull += 1;
                            (
                                commit_at(&server, &format!("cross-dir-copy-{step}"), ts, false)?,
                                1usize,
                            )
                        }
                    };
                    branches.insert("main".to_owned(), new_tip.clone());
                    main_commits_since_shallow_pull += 1;
                    main_commits_since_boundary_pull += 1;

                    let known = all_known_oids(&rx_shallow, oid_len)?;
                    let before = pack_indexes(&rx_shallow)?;
                    let repo = TransportRepository::discover(&rx_shallow)?;
                    transport::pull(
                        &repo,
                        Some(b"origin"),
                        Some(b"main"),
                        PullPolicy::FastForwardOnly,
                        &commit_req("mbt-pull", ts + 10),
                        &Options::default(),
                    )?;
                    let (new_recs, overlap, _) =
                        new_pack_stats(&rx_shallow, &before, &known, oid_len)?;
                    assert_eq!(rev_parse(&rx_shallow, "HEAD")?, new_tip, "{label}");
                    let max_recs = main_commits_since_shallow_pull * 6 + 4;
                    assert!(
                        new_recs <= max_recs,
                        "{label}: rename/empty sent {new_recs} records for {main_commits_since_shallow_pull} commits (overlap={overlap})"
                    );
                    assert!(
                        overlap <= allowed_overlap,
                        "{label}: mode={mode} overlap={overlap} > {allowed_overlap}"
                    );
                    main_commits_since_shallow_pull = 0;
                    copies_since_shallow_pull = 0;
                    fsck_strict_full(&rx_shallow)?;
                }
                // 2: Annotated tag on main + fetch with tag auto-following.
                2 => {
                    git(&server, &["checkout", "-q", "main"])?;
                    fs::write(server.join("work/sub/b.txt"), format!("tagged-{step}\n"))?;
                    git(&server, &["add", "work/sub/b.txt"])?;
                    let new_tip = commit_at(&server, &format!("tagged-{step}"), ts, false)?;
                    branches.insert("main".to_owned(), new_tip.clone());
                    main_commits_since_boundary_pull += 1;
                    let tag_name = format!("v0.{tag_counter}");
                    tag_counter += 1;
                    let date = format!("{} +0000", ts + 5);
                    let out = git_command(&server)
                        .args(["tag", "-a", "-m", &tag_name, &tag_name, &new_tip])
                        .env("GIT_AUTHOR_DATE", &date)
                        .env("GIT_COMMITTER_DATE", &date)
                        .output()?;
                    assert!(out.status.success());

                    let repo = TransportRepository::discover(&rx_shallow)?;
                    transport::pull(
                        &repo,
                        Some(b"origin"),
                        Some(b"main"),
                        PullPolicy::FastForwardOnly,
                        &commit_req("mbt-tag-pull", ts + 10),
                        &Options::default(),
                    )?;
                    assert_eq!(rev_parse(&rx_shallow, "HEAD")?, new_tip, "{label}");
                    assert_eq!(
                        rev_parse(&rx_shallow, &format!("refs/tags/{tag_name}^{{commit}}"))?,
                        new_tip,
                        "{label}: annotated tag followed"
                    );
                    main_commits_since_shallow_pull = 0;
                    copies_since_shallow_pull = 0;
                    fsck_strict_full(&rx_shallow)?;
                }
                // 3: Gitlink entry update on main (adversarial OID reuse from history[0]).
                3 => {
                    git(&server, &["checkout", "-q", "main"])?;
                    let link_target = &history[rng.usize(history.len())];
                    git(
                        &server,
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &format!("160000,{link_target},ext_mod"),
                        ],
                    )?;
                    let new_tip = commit_at(&server, &format!("gitlink-{step}"), ts, true)?;
                    branches.insert("main".to_owned(), new_tip.clone());
                    main_commits_since_boundary_pull += 1;

                    let repo = TransportRepository::discover(&rx_shallow)?;
                    transport::pull(
                        &repo,
                        Some(b"origin"),
                        Some(b"main"),
                        PullPolicy::FastForwardOnly,
                        &commit_req("mbt-gitlink", ts + 10),
                        &Options::default(),
                    )?;
                    assert_eq!(rev_parse(&rx_shallow, "HEAD")?, new_tip, "{label}");
                    main_commits_since_shallow_pull = 0;
                    copies_since_shallow_pull = 0;
                    fsck_strict_full(&rx_shallow)?;
                }
                // 4: Diverged side branch + merge (occasionally rooted BELOW the shallow cut!).
                4 => {
                    let fork_base = if rng.usize(3) == 0 {
                        // Fork below rx_shallow's cut (history[1])!
                        history[1].clone()
                    } else {
                        branches["main"].clone()
                    };
                    let side_name = format!("side_{step}");
                    git(&server, &["checkout", "-q", "-b", &side_name, &fork_base])?;
                    fs::write(
                        server.join(format!("work/{side_name}.txt")),
                        format!("s-{step}\n"),
                    )?;
                    git(&server, &["add", &format!("work/{side_name}.txt")])?;
                    let side_tip = commit_at(&server, &format!("side-{step}"), ts - 500, false)?;
                    branches.insert(side_name.clone(), side_tip);

                    git(&server, &["checkout", "-q", "main"])?;
                    let date = format!("{} +0000", ts + 20);
                    let merge = git_command(&server)
                        .args([
                            "merge",
                            "-q",
                            "--no-ff",
                            "-m",
                            &format!("merge-{step}"),
                            &side_name,
                        ])
                        .env("GIT_AUTHOR_DATE", &date)
                        .env("GIT_COMMITTER_DATE", &date)
                        .output()?;
                    assert!(merge.status.success());
                    let merged_tip = rev_parse(&server, "HEAD")?;
                    branches.insert("main".to_owned(), merged_tip.clone());
                    main_commits_since_boundary_pull += 3;
                    copies_since_boundary_pull += 1;

                    let repo = TransportRepository::discover(&rx_shallow)?;
                    transport::pull(
                        &repo,
                        Some(b"origin"),
                        Some(b"main"),
                        PullPolicy::FastForwardOnly,
                        &commit_req("mbt-merge-pull", ts + 30),
                        &Options::default(),
                    )?;
                    assert_eq!(rev_parse(&rx_shallow, "HEAD")?, merged_tip, "{label}");
                    main_commits_since_shallow_pull = 0;
                    copies_since_shallow_pull = 0;
                    fsck_strict_full(&rx_shallow)?;
                }
                // 5: Explicit pull scoping check when an unrelated branch advances.
                5 => {
                    let other_name = "unrelated_side";
                    if branches.contains_key(other_name) {
                        git(&server, &["checkout", "-q", other_name])?;
                    } else {
                        git(&server, &["checkout", "-q", "-b", other_name, &history[2]])?;
                    }
                    fs::write(server.join("other.txt"), format!("other-{step}\n"))?;
                    git(&server, &["add", "other.txt"])?;
                    let other_tip = commit_at(&server, &format!("other-{step}"), ts, false)?;
                    branches.insert(other_name.to_owned(), other_tip);
                    git(&server, &["checkout", "-q", "main"])?;

                    let repo = TransportRepository::discover(&rx_boundary)?;
                    transport::pull(
                        &repo,
                        Some(b"origin"),
                        Some(b"main"),
                        PullPolicy::FastForwardOnly,
                        &commit_req("mbt-scoped", ts + 10),
                        &Options::default(),
                    )?;
                    assert_eq!(
                        rev_parse(&rx_boundary, "HEAD")?,
                        branches["main"],
                        "{label}"
                    );
                    main_commits_since_boundary_pull = 0;
                    copies_since_boundary_pull = 0;
                    assert!(
                        !git_command(&rx_boundary)
                            .args([
                                "rev-parse",
                                "--verify",
                                "refs/remotes/origin/unrelated_side"
                            ])
                            .output()?
                            .status
                            .success(),
                        "{label}: explicit pull must not create unrelated tracking ref"
                    );
                    fsck_strict_full(&rx_boundary)?;
                }
                // 6: Local push from complete server to shallow bare receiver!
                _ => {
                    git(&server, &["checkout", "-q", "main"])?;
                    fs::write(server.join("work/sub/a.txt"), format!("push-{step}\n"))?;
                    git(&server, &["add", "work/sub/a.txt"])?;
                    let new_tip = commit_at(&server, &format!("push-{step}"), ts, false)?;
                    branches.insert("main".to_owned(), new_tip.clone());
                    main_commits_since_shallow_pull += 1;
                    main_commits_since_boundary_pull += 1;

                    let sender = TransportRepository::discover(&server)?;
                    transport::push_with(
                        &sender,
                        Some(rx_push_bare.as_os_str().as_encoded_bytes()),
                        &[PushRef {
                            source: b"refs/heads/main",
                            destination: b"refs/heads/main",
                            force: false,
                        }],
                        PushOptions::default(),
                        &Options::default(),
                    )?;
                    assert_eq!(
                        rev_parse(&rx_push_bare, "refs/heads/main")?,
                        new_tip,
                        "{label}"
                    );
                    fsck_strict_full(&rx_push_bare)?;
                }
            }
        }

        // Final strict full fsck on every receiver.
        for rx in [&rx_shallow, &rx_boundary, &rx_push_bare] {
            fsck_strict_full(rx)?;
        }
    }
    Ok(())
}

/// DST audit of shallow boundary parsing faults, missing/corrupt local `have`
/// parents, and multi-step deepening/unshallowing/re-shallowing transitions.
#[test]
fn dst_shallow_boundary_faults_and_transitions() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let server = init_git(root, "server", "sha1")?;
    for i in 0..10 {
        let p = server.join(format!("keep/f_{i:02}.txt"));
        fs::create_dir_all(p.parent().ok_or("parent")?)?;
        fs::write(&p, format!("keep-{i}\n"))?;
    }
    fs::write(server.join("active.txt"), b"v0\n")?;
    git(&server, &["add", "."])?;
    let mut commits = vec![commit_at(&server, "c0", 1_700_000_000, false)?];
    for i in 1..=8 {
        fs::write(server.join("active.txt"), format!("v{i}\n"))?;
        git(&server, &["add", "active.txt"])?;
        commits.push(commit_at(
            &server,
            &format!("c{i}"),
            1_700_000_000 + i * 100,
            false,
        )?);
    }

    // 1. Corrupt / malformed `.git/shallow` inputs must fail closed before any write.
    let blob_oid = rev_parse(&server, "HEAD:active.txt")?;
    let tree_oid = rev_parse(&server, "HEAD^{tree}")?;
    for (case, content) in [
        ("short-hex", "deadbeef\n".to_owned()),
        ("non-hex", format!("{}\n", "z".repeat(40))),
        ("wrong-len", format!("{}\n", "a".repeat(64))),
        ("blob-oid", format!("{blob_oid}\n")),
        ("tree-oid", format!("{tree_oid}\n")),
    ] {
        let rx = root.join(format!("fault-{case}"));
        shallow_clone(&server, &rx, 3, false)?;
        let tip_before = rev_parse(&rx, "HEAD")?;
        fs::write(rx.join(".git/shallow"), &content)?;

        // Advance server won't even be needed if we force a fetch of a new ref or commit.
        let repo = TransportRepository::discover(&rx)?;
        let res = transport::fetch_with(
            &repo,
            b"origin",
            FetchOptions {
                refspecs: &[b"refs/heads/main:refs/remotes/origin/check"],
                ..Default::default()
            },
            &Options::default(),
        );
        assert!(
            res.is_err(),
            "{case}: malformed shallow boundary must fail closed"
        );
        assert_eq!(rev_parse(&rx, "HEAD")?, tip_before, "{case}: HEAD mutated");
        assert!(
            !git_command(&rx)
                .args(["rev-parse", "--verify", "refs/remotes/origin/check"])
                .output()?
                .status
                .success(),
            "{case}: ref leaked on shallow fault"
        );
        let (locks, quarantines) = has_locks_or_quarantines(&rx.join(".git"))?;
        assert_eq!(
            (locks, quarantines),
            (0, 0),
            "{case}: leaked locks/quarantines"
        );
    }

    // 2. Dangling local branch ref pointing to a REAL commit present on the
    //    server (specifically `c9`, the incoming tip being pulled on `main`!):
    //    without local ODB presence filtering, `Peer::Local` would offer `c9`
    //    in `haves`, the server would exclude `c9`, and quarantine validation
    //    would fail the pull of healthy `main`.
    {
        let rx = root.join("dangling-have");
        shallow_clone(&server, &rx, 3, false)?;
        fs::write(server.join("active.txt"), b"v9\n")?;
        git(&server, &["add", "active.txt"])?;
        let c9 = commit_at(&server, "c9", 1_700_001_000, false)?;
        fs::write(rx.join(".git/refs/heads/broken_local"), format!("{c9}\n"))?;

        let repo = TransportRepository::discover(&rx)?;
        transport::pull(
            &repo,
            Some(b"origin"),
            Some(b"main"),
            PullPolicy::FastForwardOnly,
            &commit_req("pull-with-dangling", 1_700_001_100),
            &Options::default(),
        )?;
        assert_eq!(rev_parse(&rx, "HEAD")?, c9);
        // Remove the intentionally dangling ref and verify full fsck.
        fs::remove_file(rx.join(".git/refs/heads/broken_local"))?;
        fsck_strict_full(&rx)?;
        commits.push(c9);
    }

    // 3. Full state-machine transition chain on one receiver:
    //    shallow(depth=2) -> incremental pull -> deepen(2) -> incremental pull
    //    -> depth(3) -> incremental pull -> unshallow -> incremental pull.
    {
        let rx = root.join("transitions");
        shallow_clone(&server, &rx, 2, false)?;
        git(&rx, &["repack", "-adq"])?;

        let count_reachable = |p: &Path| -> Result<usize> {
            let out = String::from_utf8(git(p, &["rev-list", "--count", "HEAD"])?.stdout)?;
            Ok(out.trim().parse()?)
        };
        assert_eq!(count_reachable(&rx)?, 2);

        let mut ts = 1_700_002_000;
        let mut advance_and_pull = |label: &str| -> Result {
            ts += 100;
            fs::write(server.join("active.txt"), format!("{label}-{ts}\n"))?;
            git(&server, &["add", "active.txt"])?;
            let tip = commit_at(&server, label, ts, false)?;
            let known = all_known_oids(&rx, 20)?;
            let before = pack_indexes(&rx)?;
            let repo = TransportRepository::discover(&rx)?;
            reset_validation_counters();
            transport::pull(
                &repo,
                Some(b"origin"),
                Some(b"main"),
                PullPolicy::FastForwardOnly,
                &commit_req(label, ts + 10),
                &Options::default(),
            )?;
            let (recs, overlap, _) = new_pack_stats(&rx, &before, &known, 20)?;
            assert_eq!(rev_parse(&rx, "HEAD")?, tip, "{label}");
            assert!(recs <= 5, "{label}: expected O(1) records, got {recs}");
            assert_eq!(overlap, 0, "{label}: overlap={overlap}");
            assert_eq!(validation_counters().existing_blob_checks, 0, "{label}");
            fsck_strict_full(&rx)?;
            Ok(())
        };

        advance_and_pull("inc-1")?;
        assert_eq!(count_reachable(&rx)?, 3);

        // Deepen by 2 commits.
        {
            let repo = TransportRepository::discover(&rx)?;
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    deepen: NonZeroU32::new(2),
                    ..Default::default()
                },
                &Options::default(),
            )?;
            fsck_strict_full(&rx)?;
            assert_eq!(count_reachable(&rx)?, 5);
        }
        advance_and_pull("inc-2")?;
        assert_eq!(count_reachable(&rx)?, 6);

        // Re-shallow via --depth=3.
        {
            let repo = TransportRepository::discover(&rx)?;
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    depth: NonZeroU32::new(3),
                    ..Default::default()
                },
                &Options::default(),
            )?;
            fsck_strict_full(&rx)?;
            assert_eq!(count_reachable(&rx)?, 3);
        }
        advance_and_pull("inc-3")?;
        assert_eq!(count_reachable(&rx)?, 4);

        // Unshallow completely.
        {
            let repo = TransportRepository::discover(&rx)?;
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    unshallow: true,
                    ..Default::default()
                },
                &Options::default(),
            )?;
            assert!(!rx.join(".git/shallow").exists());
            fsck_strict_full(&rx)?;
            assert!(count_reachable(&rx)? >= commits.len() + 3);
        }
        advance_and_pull("inc-4-complete")?;
    }

    Ok(())
}

/// Controlled n / 2n / 4n scaling probes proving:
/// 1. 1-commit incremental pull on an N-commit shallow local repo transfers
///    O(1) pack records, O(1) pack bytes, and O(1) validation reads as N grows.
/// 2. `have_closure_for_wants` on an N-commit repo touches O(1) commits and
///    O(1) tree pairs for BOTH fast-forward (Phase 1a) and diverged (Phase 1b)!
#[test]
fn scaling_shallow_local_pull_and_have_closure_o1_probes() -> Result {
    let sizes = [32usize, 64, 128];
    let mut shallow_records = Vec::new();
    let mut shallow_bytes = Vec::new();
    let mut shallow_commits_visited = Vec::new();
    let mut shallow_tree_pairs = Vec::new();
    let mut shallow_existing_reads = Vec::new();
    let mut diverged_commits_visited = Vec::new();

    for &n in &sizes {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let server = init_git(root, "server", "sha1")?;

        // Use fast-import to generate an N-commit history with N files inside
        // fixed top-level bucket directories (`keep_a/`, `keep_b/`) plus one
        // `active/file.txt` so root-tree size stays O(1) as N scales!
        let mut import = git_command(&server)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let mut pipe = std::io::BufWriter::new(import.stdin.take().ok_or("stdin")?);
            for i in 0..n {
                let ts = 1_700_000_000 + (i as i64) * 60;
                writeln!(
                    pipe,
                    "commit refs/heads/main\nmark :{}\ncommitter Scale <s@example.invalid> {ts} +0000\ndata {}\nc{i}",
                    i + 1,
                    format!("c{i}").len()
                )?;
                if i > 0 {
                    writeln!(pipe, "from :{i}")?;
                }
                let bucket = if i % 2 == 0 { "keep_a" } else { "keep_b" };
                let payload = format!("historical-blob-{i:04}-payload\n");
                writeln!(
                    pipe,
                    "M 100644 inline {bucket}/item_{i:04}.txt\ndata {}\n{payload}",
                    payload.len()
                )?;
                let active = format!("active-v{i}\n");
                writeln!(
                    pipe,
                    "M 100644 inline active/file.txt\ndata {}\n{active}",
                    active.len()
                )?;
            }
            writeln!(pipe, "done")?;
        }
        assert!(import.wait()?.success());
        git(&server, &["checkout", "-q", "-f", "main"])?;
        git(&server, &["repack", "-adq"])?;

        // Shallow clone at depth = N/2 (matching boundary on a shallow local repo).
        let rx = root.join("rx-shallow");
        shallow_clone(&server, &rx, (n / 2) as u32, false)?;
        git(&rx, &["repack", "-adq"])?;

        // Add 1 new commit on server changing ONLY `active/file.txt`.
        fs::write(server.join("active/file.txt"), format!("next-{n}\n"))?;
        git(&server, &["add", "active/file.txt"])?;
        let new_tip = commit_at(&server, "one-new", 1_700_500_000, false)?;

        let known = all_known_oids(&rx, 20)?;
        let before = pack_indexes(&rx)?;
        let repo = TransportRepository::discover(&rx)?;
        reset_have_closure_counters();
        reset_validation_counters();
        transport::pull(
            &repo,
            Some(b"origin"),
            Some(b"main"),
            PullPolicy::FastForwardOnly,
            &commit_req("scale-pull", 1_700_500_100),
            &Options::default(),
        )?;
        let hc = have_closure_counters();
        let vc = validation_counters();
        let (recs, overlap, bytes) = new_pack_stats(&rx, &before, &known, 20)?;
        assert_eq!(rev_parse(&rx, "HEAD")?, new_tip);
        assert_eq!(overlap, 0, "N={n}: must not re-send already-packed objects");
        assert_eq!(vc.existing_blob_checks, 0, "N={n}: must not rehash blobs");
        fsck_strict_full(&rx)?;

        shallow_records.push(recs);
        shallow_bytes.push(bytes);
        shallow_commits_visited.push(hc.commits_visited);
        shallow_tree_pairs.push(hc.tree_pairs_diffed);
        shallow_existing_reads.push(vc.existing_reads);

        // Diverged Phase 1b scaling probe: create 1 local commit on rx and 1
        // different commit on server (both rooted at `new_tip`), point
        // `refs/remotes/origin/main` at a diverged sibling commit (simulating a
        // remote force-push!), and fetch so Phase 1b two-color commit-date walk
        // runs on an N-commit history!
        fs::write(rx.join("active/file.txt"), format!("local-div-{n}\n"))?;
        git(&rx, &["add", "active/file.txt"])?;
        let local_div = commit_at(&rx, "local-div", 1_700_500_200, false)?;

        // Force-push style rewrite on server from `new_tip` -> `div_tip` AND move
        // `origin/main` on rx to `local_div` so `haves = {local_div}` diverges
        // from `wants = {div_tip}` at `new_tip` (depth 1 from tips, depth N from root!).
        git(&server, &["checkout", "-q", "-b", "div-branch", &new_tip])?;
        fs::write(server.join("active/file.txt"), format!("remote-div-{n}\n"))?;
        git(&server, &["add", "active/file.txt"])?;
        let div_tip = commit_at(&server, "remote-div", 1_700_500_300, false)?;
        git(&server, &["branch", "-f", "main", &div_tip])?;
        git(&server, &["checkout", "-q", "main"])?;
        git(&server, &["branch", "-D", "div-branch"])?;

        // Push `local_div` to a temp ref on server so server knows `local_div`
        // (Phase 1b can walk `local_div -> new_tip` as UNINTERESTING!).
        git(
            &rx,
            &[
                "push",
                "-q",
                server.to_str().ok_or("utf8")?,
                "HEAD:refs/heads/old-main",
            ],
        )?;
        git(&rx, &["update-ref", "refs/remotes/origin/main", &local_div])?;

        let repo_reopened = TransportRepository::discover(&rx)?;
        reset_have_closure_counters();
        transport::fetch(&repo_reopened, b"origin", &Options::default())?;
        let hc_div = have_closure_counters();
        assert_eq!(rev_parse(&rx, "refs/remotes/origin/main")?, div_tip);
        assert!(
            hc_div.general_fallbacks >= 1,
            "N={n}: expected diverged fetch to exercise Phase 1b"
        );
        fsck_strict_full(&rx)?;
        diverged_commits_visited.push(hc_div.commits_visited);
    }

    // Strict O(1) assertions across n=32 -> 2n=64 -> 4n=128:
    assert_eq!(
        shallow_records[0], shallow_records[2],
        "shallow pull pack records must stay constant across n/2n/4n: {shallow_records:?}"
    );
    assert!(
        shallow_records[2] <= 5,
        "expected <= 5 records for 1-file shallow pull, got {shallow_records:?}"
    );
    assert!(
        shallow_bytes[2] <= shallow_bytes[0] + 512,
        "shallow pull pack bytes must stay O(1) across n/2n/4n: {shallow_bytes:?}"
    );
    assert_eq!(
        shallow_commits_visited[0], shallow_commits_visited[2],
        "have_closure Phase 1a commits visited must stay O(1): {shallow_commits_visited:?}"
    );
    assert!(
        shallow_commits_visited[2] <= 2,
        "have_closure Phase 1a visited too many commits: {shallow_commits_visited:?}"
    );
    assert_eq!(
        shallow_tree_pairs[0], shallow_tree_pairs[2],
        "have_closure tree pairs diffed must stay O(1): {shallow_tree_pairs:?}"
    );
    assert!(
        shallow_tree_pairs[2] <= 3,
        "have_closure diffed too many tree pairs: {shallow_tree_pairs:?}"
    );
    assert_eq!(
        shallow_existing_reads[0], shallow_existing_reads[2],
        "validation existing reads must stay O(1): {shallow_existing_reads:?}"
    );
    // Diverged Phase 1b visits O(1) commits (independent of history depth N!):
    assert_eq!(
        diverged_commits_visited[0], diverged_commits_visited[2],
        "have_closure Phase 1b commits visited must stay O(1) on 1-commit divergence: {diverged_commits_visited:?}"
    );
    assert!(
        diverged_commits_visited[2] <= 16,
        "have_closure Phase 1b visited too many commits: {diverged_commits_visited:?}"
    );
    Ok(())
}

/// Failpoint crash-recovery DST for shallow local fetches (both unchanged
/// boundary incremental fetch and boundary-changing deepen/unshallow fetch).
#[cfg(all(feature = "failpoints", debug_assertions))]
mod shallow_failpoints {
    use std::process::Command;

    use rgit_core::Repository;

    use super::*;

    #[test]
    fn dst_shallow_failpoint_child_action() -> Result {
        let (Some(mode), Some(path)) = (
            std::env::var_os("RGIT_SHALLOW_FP_MODE"),
            std::env::var_os("RGIT_SHALLOW_FP_PATH"),
        ) else {
            return Ok(());
        };
        let repo_path = PathBuf::from(path);
        let repo = TransportRepository::discover(&repo_path)?;
        let result = match mode.to_string_lossy().as_ref() {
            "incremental" => transport::fetch(&repo, b"origin", &Options::default()).map(|_| ()),
            "deepen" => transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    deepen: NonZeroU32::new(2),
                    ..Default::default()
                },
                &Options::default(),
            )
            .map(|_| ()),
            "unshallow" => transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    unshallow: true,
                    ..Default::default()
                },
                &Options::default(),
            )
            .map(|_| ()),
            other => return Err(format!("unknown mode {other}").into()),
        };
        match result {
            Ok(()) => println!("FP_OUTCOME ok"),
            Err(err) => println!("FP_OUTCOME err: {err}"),
        }
        Ok(())
    }

    #[test]
    fn dst_shallow_local_fetch_failpoint_crash_recovery() -> Result {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let server = init_git(root, "server", "sha1")?;
        for i in 0..6 {
            fs::write(server.join("file.txt"), format!("v{i}\n"))?;
            git(&server, &["add", "file.txt"])?;
            commit_at(&server, &format!("c{i}"), 1_700_000_000 + i * 100, false)?;
        }
        let rx_base = root.join("rx-base");
        shallow_clone(&server, &rx_base, 2, false)?;
        // Advance server by 1 commit for incremental cuts.
        fs::write(server.join("file.txt"), b"v6\n")?;
        git(&server, &["add", "file.txt"])?;
        let new_tip = commit_at(&server, "c6", 1_700_001_000, false)?;

        let cases = [
            ("incremental", "transport.fetch-before-validate"),
            ("incremental", "transport.pack-validated"),
            ("incremental", "transport.pack-before-index"),
            ("incremental", "transport.fetch-before-refs"),
            ("incremental", "transport.fetch-head-before-rename"),
            ("deepen", "transport.shallow-before-publish"),
            ("deepen", "transport.shallow-after-index"),
            ("deepen", "transport.fetch-before-refs"),
            ("unshallow", "transport.shallow-before-publish"),
            ("unshallow", "transport.shallow-after-index"),
            ("unshallow", "transport.fetch-before-refs"),
        ];

        fn copy_dir_all(src: &Path, dst: &Path) -> Result {
            fs::create_dir_all(dst)?;
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                let ty = entry.file_type()?;
                let dst_path = dst.join(entry.file_name());
                if ty.is_dir() {
                    copy_dir_all(&entry.path(), &dst_path)?;
                } else {
                    fs::copy(entry.path(), dst_path)?;
                }
            }
            Ok(())
        }

        let exe = std::env::current_exe()?;
        for (idx, (mode, point)) in cases.into_iter().enumerate() {
            let rx = root.join(format!("rx-fp-{idx}-{mode}"));
            // Fresh shallow clone for each cut so every fault is isolated.
            copy_dir_all(&rx_base, &rx)?;

            let out = Command::new(&exe)
                .args([
                    "--exact",
                    "transport_have_closure_shallow_audit::shallow_failpoints::dst_shallow_failpoint_child_action",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RGIT_FAILPOINT", format!("{point}:error"))
                .env("RGIT_SHALLOW_FP_MODE", mode)
                .env("RGIT_SHALLOW_FP_PATH", &rx)
                .output()?;
            assert!(
                out.status.success(),
                "{mode}/{point}: child test runner failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout)?;
            assert!(
                stdout.contains("FP_OUTCOME err:"),
                "{mode}/{point}: expected failpoint injection error, got:\n{stdout}"
            );

            // Immediately after simulated crash:
            // 1. Zero leaked `.lock` files or `.rgit-quarantine-*` dirs.
            let (locks, quarantines) = has_locks_or_quarantines(&rx.join(".git"))?;
            assert_eq!(
                (locks, quarantines),
                (0, 0),
                "{mode}/{point}: leaked locks={locks} quarantines={quarantines}"
            );
            // 2. Repository remains strictly valid (`git fsck --strict --full`).
            fsck_strict_full(&rx)?;

            // 3. Re-running the same fetch without the failpoint succeeds cleanly!
            let reopened = TransportRepository::discover(&rx)?;
            match mode {
                "incremental" => {
                    transport::fetch(&reopened, b"origin", &Options::default())?;
                }
                "deepen" => {
                    transport::fetch_with(
                        &reopened,
                        b"origin",
                        FetchOptions {
                            deepen: NonZeroU32::new(2),
                            ..Default::default()
                        },
                        &Options::default(),
                    )?;
                }
                "unshallow" => {
                    if rx.join(".git/shallow").exists() {
                        transport::fetch_with(
                            &reopened,
                            b"origin",
                            FetchOptions {
                                unshallow: true,
                                ..Default::default()
                            },
                            &Options::default(),
                        )?;
                    } else {
                        // `transport.fetch-before-refs` fires after the complete
                        // pack is indexed and `.git/shallow` is removed; an
                        // ordinary fetch completes ref publication cleanly.
                        transport::fetch(&reopened, b"origin", &Options::default())?;
                    }
                    assert!(
                        !rx.join(".git/shallow").exists(),
                        "{mode}/{point}: still shallow"
                    );
                }
                _ => unreachable!(),
            }
            assert_eq!(
                rev_parse(&rx, "refs/remotes/origin/main")?,
                new_tip,
                "{mode}/{point}: recovery did not reach expected tip"
            );
            fsck_strict_full(&rx)?;
            // Confirm fresh rgit open succeeds too.
            let _ = Repository::discover(&rx)?;
        }
        Ok(())
    }
}
