//! Integration tests for explicit-pull ref scoping, large-ref HEAD/tip haves
//! prioritization, frontier `have_closure_for_wants`, and safe incremental
//! shallow local fetch/pull/push across SHA-1 and SHA-256.
#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use rgit_core::{
    ObjectId, Repository,
    transport::{
        self, CloneOptions, FetchOptions, Options, PullPolicy, PushOptions, PushRef, ShallowCut,
        TransportRepository, have_closure_counters, reset_have_closure_counters,
        reset_validation_counters, validation_counters,
    },
    write::{CommitRequest, RefFormat, Signature},
};

use crate::common::{Result, git, git_command};

fn sig(seconds: i64) -> Signature {
    Signature {
        name: b"TransportTest".to_vec(),
        email: b"transport@example.invalid".to_vec(),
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

fn commit_file(repo: &Path, rel: &str, content: &str, ts: i64) -> Result<String> {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content)?;
    git(repo, &["add", rel])?;
    let date = format!("{ts} +0000");
    let out = git_command(repo)
        .args(["commit", "-q", "-m", content.trim()])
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

fn count_new_pack_records(
    repo: &Path,
    before: &BTreeSet<PathBuf>,
    known: &BTreeSet<Vec<u8>>,
    oid_len: usize,
) -> Result<(usize, usize)> {
    let after = pack_indexes(repo)?;
    let mut total = 0;
    let mut overlap = 0;
    for path in after.difference(before) {
        for oid in pack_idx_oids(path, oid_len)? {
            total += 1;
            if known.contains(&oid) {
                overlap += 1;
            }
        }
    }
    Ok((total, overlap))
}

#[test]
fn explicit_pull_scopes_to_target_branch_only() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let remote = init_git(root, "remote", "sha1")?;
    commit_file(&remote, "base.txt", "base\n", 1_700_000_000)?;
    for i in 0..16 {
        let branch = format!("feat/{i:02}");
        git(&remote, &["checkout", "-q", "-b", &branch, "main"])?;
        commit_file(
            &remote,
            &format!("f_{i:02}.txt"),
            &format!("v1-{i}\n"),
            1_700_000_100 + i,
        )?;
    }
    git(&remote, &["checkout", "-q", "main"])?;

    let client = root.join("client");
    transport::clone(
        remote.as_os_str().as_encoded_bytes(),
        &client,
        false,
        true,
        &Options::default(),
    )?;

    let before_feat0 = rev_parse(&client, "refs/remotes/origin/feat/00")?;
    let before_feat15 = rev_parse(&client, "refs/remotes/origin/feat/15")?;

    // Advance every unrelated branch and `main` on the remote.
    for i in 0..16 {
        let branch = format!("feat/{i:02}");
        git(&remote, &["checkout", "-q", &branch])?;
        commit_file(
            &remote,
            &format!("f_{i:02}.txt"),
            &format!("v2-{i}\n"),
            1_700_001_000 + i,
        )?;
    }
    git(&remote, &["checkout", "-q", "main"])?;
    let new_main = commit_file(&remote, "base.txt", "main-v2\n", 1_700_002_000)?;

    // Also configure an explicit forced tag refspec pointing to an unrelated branch;
    // explicit `pull origin main` must NOT fetch/update it, whereas implicit `pull` must.
    git(&remote, &["checkout", "-q", "feat/00"])?;
    git(
        &remote,
        &["tag", "-a", "-m", "unrelated-v1", "unrelated_tag"],
    )?;
    git(&remote, &["checkout", "-q", "main"])?;
    git(
        &client,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/tags/unrelated_tag:refs/tags/unrelated_tag",
        ],
    )?;

    // Explicit `pull origin main` must only advance `main` and `refs/remotes/origin/main`,
    // and must NOT fetch configured unrelated tag tracking refspecs.
    let repo = TransportRepository::discover(&client)?;
    transport::pull(
        &repo,
        Some(b"origin"),
        Some(b"main"),
        PullPolicy::FastForwardOnly,
        &commit_req("pull", 1_700_002_100),
        &Options::default(),
    )?;

    assert_eq!(rev_parse(&client, "HEAD")?, new_main);
    assert_eq!(rev_parse(&client, "refs/remotes/origin/main")?, new_main);
    assert_eq!(
        rev_parse(&client, "refs/remotes/origin/feat/00")?,
        before_feat0
    );
    assert_eq!(
        rev_parse(&client, "refs/remotes/origin/feat/15")?,
        before_feat15
    );
    assert!(
        !git_command(&client)
            .args(["rev-parse", "--verify", "refs/tags/unrelated_tag"])
            .output()?
            .status
            .success(),
        "explicit pull must not fetch configured tag tracking refspec"
    );
    let fetch_head = fs::read_to_string(client.join(".git/FETCH_HEAD"))?;
    assert_eq!(fetch_head.lines().count(), 1, "FETCH_HEAD: {fetch_head}");
    assert!(fetch_head.contains("branch 'main'"));
    fsck_strict_full(&client)?;

    // Implicit `pull` (no explicit branch) still updates configured tracking branches and tags.
    let new_main2 = commit_file(&remote, "base.txt", "main-v3\n", 1_700_003_000)?;
    let expected_feat0 = rev_parse(&remote, "refs/heads/feat/00")?;
    let expected_tag = rev_parse(&remote, "refs/tags/unrelated_tag")?;
    transport::pull(
        &repo,
        None,
        None,
        PullPolicy::FastForwardOnly,
        &commit_req("pull", 1_700_003_100),
        &Options::default(),
    )?;
    assert_eq!(rev_parse(&client, "HEAD")?, new_main2);
    assert_eq!(
        rev_parse(&client, "refs/remotes/origin/feat/00")?,
        expected_feat0
    );
    assert_eq!(rev_parse(&client, "refs/tags/unrelated_tag")?, expected_tag);
    fsck_strict_full(&client)?;
    Ok(())
}

/// In-process `SshRunner` that drives `transport::server::upload_pack` over
/// memory channels and records every client wire byte so tests can inspect
/// the exact `have` lines emitted by `Peer::Network`.
struct RecordingUploadPackRunner {
    remote_dir: PathBuf,
    sent_wire: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) if chunk.is_empty() => continue,
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

struct ChannelWriter {
    tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    log: Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>,
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if let Some(log) = &self.log
            && let Ok(mut guard) = log.lock()
        {
            guard.extend_from_slice(data);
        }
        let Some(tx) = &self.tx else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "channel closed",
            ));
        };
        tx.send(data.to_vec())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "peer closed"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RecordingUploadSession {
    writer: ChannelWriter,
    reader: ChannelReader,
    server: Option<std::thread::JoinHandle<std::result::Result<(), transport::Error>>>,
}

impl std::io::Read for RecordingUploadSession {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(out)
    }
}

impl std::io::Write for RecordingUploadSession {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.writer.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

impl transport::SshSession for RecordingUploadSession {
    fn finish(mut self: Box<Self>) -> std::io::Result<()> {
        self.writer.tx = None;
        if let Some(handle) = self.server.take() {
            handle
                .join()
                .map_err(|_| std::io::Error::other("upload-pack thread panicked"))?
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

impl Drop for RecordingUploadSession {
    fn drop(&mut self) {
        self.writer.tx = None;
        if let Some(handle) = self.server.take() {
            let _ = handle.join();
        }
    }
}

impl transport::SshRunner for RecordingUploadPackRunner {
    fn open(
        &self,
        _target: &transport::SshTarget,
        service: transport::SshService,
        _settings: &transport::SshSettings,
        _cancellation: &transport::Cancellation,
    ) -> std::io::Result<Box<dyn transport::SshSession>> {
        assert_eq!(service, transport::SshService::Upload);
        let (c2s_tx, c2s_rx) = std::sync::mpsc::channel();
        let (s2c_tx, s2c_rx) = std::sync::mpsc::channel();
        let dir = self.remote_dir.clone();
        let server = std::thread::spawn(move || {
            let repo = Repository::discover(&dir)?;
            let mut input = ChannelReader {
                rx: c2s_rx,
                buf: Vec::new(),
                pos: 0,
            };
            let mut output = ChannelWriter {
                tx: Some(s2c_tx),
                log: None,
            };
            transport::server::upload_pack(
                &repo,
                transport::server::Protocol::V2,
                transport::server::ServiceMode::Stateful,
                &mut input,
                &mut output,
            )
        });
        Ok(Box::new(RecordingUploadSession {
            writer: ChannelWriter {
                tx: Some(c2s_tx),
                log: Some(self.sent_wire.clone()),
            },
            reader: ChannelReader {
                rx: s2c_rx,
                buf: Vec::new(),
                pos: 0,
            },
            server: Some(server),
        }))
    }
}

#[test]
fn large_ref_repo_prioritizes_head_and_updated_tips_in_haves() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let remote = init_git(root, "remote", "sha1")?;

    // Seed 60 files across nested directories so a full resend would transfer >60 objects.
    for i in 0..60 {
        let path = remote.join(format!("pkg/d{:02}/file_{i:02}.txt", i / 10));
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(&path, format!("payload-{i:02}\n"))?;
    }
    git(&remote, &["add", "."])?;
    git(&remote, &["commit", "-q", "-m", "base"])?;
    let base = rev_parse(&remote, "HEAD")?;

    // Create 601 DISTINCT commit OIDs via fast-import (>128 old local cap AND >512 network cap).
    let mut fi = String::new();
    for i in 0..601 {
        let msg = format!("branch-tip-{i:04}");
        fi.push_str(&format!(
            "commit refs/heads/b_{i:04}\n\
             committer Bench <bench@example.invalid> {} +0000\n\
             data {}\n{msg}\n\
             from {base}\n",
            1_700_000_100 + i,
            msg.len()
        ));
    }
    fi.push_str("done\n");
    let mut importer = git_command(&remote)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    use std::io::Write;
    importer
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(fi.as_bytes())?;
    assert!(importer.wait()?.success());

    // Pick the branch whose commit OID is the lexicographically LARGEST among all 601
    // distinct tips! Because `prior_tips` and `tips` are sorted `BTreeSet<Oid>`, any
    // unprioritized `.take(128)` or `.take(512)` is guaranteed to truncate this OID!
    let refs_out = String::from_utf8(
        git(
            &remote,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname:short)",
                "refs/heads/b_*",
            ],
        )?
        .stdout,
    )?;
    let (active_old_oid, active_branch) = refs_out
        .lines()
        .filter_map(|line| line.split_once(' '))
        .max_by(|(oid_a, _), (oid_b, _)| oid_a.cmp(oid_b))
        .map(|(oid, name)| (oid.to_owned(), name.to_owned()))
        .ok_or("no branches created")?;
    assert_eq!(refs_out.lines().count(), 601);

    git(&remote, &["checkout", "-q", &active_branch])?;
    git(&remote, &["pack-refs", "--all"])?;
    git(&remote, &["repack", "-adq"])?;

    // Clone two clients: one for implicit Peer::Local fetch, one for Peer::Network fetch.
    let client_local = root.join("client-local");
    transport::clone(
        remote.as_os_str().as_encoded_bytes(),
        &client_local,
        false,
        true,
        &Options::default(),
    )?;
    git(&client_local, &["pack-refs", "--all"])?;
    git(&client_local, &["repack", "-adq"])?;

    let client_net = root.join("client-net");
    transport::clone(
        remote.as_os_str().as_encoded_bytes(),
        &client_net,
        false,
        true,
        &Options::default(),
    )?;
    git(&client_net, &["pack-refs", "--all"])?;
    git(&client_net, &["repack", "-adq"])?;
    git(
        &client_net,
        &["remote", "set-url", "origin", "ssh://test.invalid/repo.git"],
    )?;

    // Advance ONLY the max-OID active branch by 1 commit changing 1 file.
    let new_tip = commit_file(&remote, "pkg/d00/file_00.txt", "updated\n", 1_700_010_000)?;

    // 1. Implicit Peer::Local `fetch origin` (all 601 distinct prior_tips eligible!).
    {
        let known: BTreeSet<Vec<u8>> = pack_indexes(&client_local)?
            .iter()
            .flat_map(|p| pack_idx_oids(p, 20).unwrap_or_default())
            .collect();
        let before = pack_indexes(&client_local)?;
        let repo = TransportRepository::discover(&client_local)?;
        reset_have_closure_counters();
        reset_validation_counters();
        transport::fetch(&repo, b"origin", &Options::default())?;
        let (new_records, overlap) = count_new_pack_records(&client_local, &before, &known, 20)?;
        assert_eq!(
            rev_parse(
                &client_local,
                &format!("refs/remotes/origin/{active_branch}")
            )?,
            new_tip
        );
        assert!(
            new_records <= 6,
            "implicit local fetch should prioritize max-OID HEAD/updated tip; got {new_records} records (overlap={overlap})"
        );
        assert_eq!(
            overlap, 0,
            "incremental local fetch must not re-send packed objects"
        );
        fsck_strict_full(&client_local)?;
    }

    // 2. Implicit Peer::Network `fetch origin` via in-process SSH upload-pack:
    //    601 distinct refs > 512 cap; verify `have <active_old_oid>` IS sent on the wire
    //    (not truncated!) and only <= 6 pack records are transferred!
    {
        let known: BTreeSet<Vec<u8>> = pack_indexes(&client_net)?
            .iter()
            .flat_map(|p| pack_idx_oids(p, 20).unwrap_or_default())
            .collect();
        let before = pack_indexes(&client_net)?;
        let wire_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let opts = Options {
            ssh_runner: Some(Box::new(RecordingUploadPackRunner {
                remote_dir: remote.clone(),
                sent_wire: wire_log.clone(),
            })),
            ..Default::default()
        };
        let repo = TransportRepository::discover(&client_net)?;
        transport::fetch(&repo, b"origin", &opts)?;
        let (new_records, overlap) = count_new_pack_records(&client_net, &before, &known, 20)?;
        assert_eq!(
            rev_parse(&client_net, &format!("refs/remotes/origin/{active_branch}"))?,
            new_tip
        );
        let wire_text = String::from_utf8_lossy(&wire_log.lock().map_err(|_| "wire log poisoned")?)
            .into_owned();
        let expected_have = format!("have {active_old_oid}\n");
        assert!(
            wire_text.contains(&expected_have),
            "Peer::Network truncated max-OID HEAD/updated tip ({active_old_oid}) out of 512-cap haves!"
        );
        assert!(
            new_records <= 6,
            "Peer::Network fetch should send O(1) pack records; got {new_records} (overlap={overlap})"
        );
        assert_eq!(
            overlap, 0,
            "Peer::Network incremental fetch must not re-send packed objects"
        );
        fsck_strict_full(&client_net)?;
    }
    Ok(())
}

#[test]
fn shallow_local_fetch_pull_and_push_matrix_sha1_and_sha256() -> Result {
    for (hash, oid_len) in [("sha1", 20usize), ("sha256", 32usize)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        // Build a complete server with 12 commits and 40 unchanged files across subdirs.
        let server = init_git(root, "server", hash)?;
        for i in 0..40 {
            let p = server.join(format!("lib/m{:02}/f_{i:02}.txt", i / 8));
            fs::create_dir_all(p.parent().ok_or("parent")?)?;
            fs::write(&p, format!("initial-{i}\n"))?;
        }
        git(&server, &["add", "."])?;
        git(&server, &["commit", "-q", "-m", "c0"])?;
        let mut commits = vec![rev_parse(&server, "HEAD")?];
        for step in 1..=10 {
            commits.push(commit_file(
                &server,
                "lib/m00/f_00.txt",
                &format!("step-{step}\n"),
                1_700_000_000 + step * 100,
            )?);
        }
        git(&server, &["repack", "-adq"])?;

        // 1. Track A receiver-only shallow boundary: complete server + complete client
        //    with `.git/shallow` containing HEAD~5.
        let rx_only = root.join("rx-only");
        transport::clone(
            server.as_os_str().as_encoded_bytes(),
            &rx_only,
            false,
            true,
            &Options::default(),
        )?;
        git(&rx_only, &["repack", "-adq"])?;
        fs::write(rx_only.join(".git/shallow"), format!("{}\n", commits[5]))?;

        // 2. Real shallow clone (depth=4) from complete server (receiver shallower than server).
        let rx_shallow = root.join("rx-shallow");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &rx_shallow,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(4),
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
        git(&rx_shallow, &["repack", "-adq"])?;

        // 3. Matching shallow boundary on both server and client (clone shallow server).
        let shallow_server = root.join("shallow-server");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &shallow_server,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(5),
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
        git(&shallow_server, &["repack", "-adq"])?;
        let rx_matching = root.join("rx-matching");
        transport::clone(
            shallow_server.as_os_str().as_encoded_bytes(),
            &rx_matching,
            false,
            true,
            &Options::default(),
        )?;
        git(&rx_matching, &["repack", "-adq"])?;

        // 4. Ghost/missing shallow boundary entry on a REAL shallow receiver
        //    (must clear haves and disable common_tips before fetching!).
        let rx_ghost = root.join("rx-ghost");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &rx_ghost,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(4),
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
        git(&rx_ghost, &["repack", "-adq"])?;
        let existing_cut = fs::read_to_string(rx_ghost.join(".git/shallow"))?;
        let ghost_oid = "a".repeat(oid_len * 2);
        fs::write(
            rx_ghost.join(".git/shallow"),
            format!("{existing_cut}{ghost_oid}\n"),
        )?;

        // 5. Partial/promisor shallow receiver (must NOT assume full closure from haves).
        let rx_promisor = root.join("rx-promisor");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &rx_promisor,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(4),
                cut: ShallowCut::default(),
                single_branch: true,
                branch: None,
                filter: Some(b"blob:none"),
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            &Options::default(),
        )?;

        // Advance both servers by 1 commit changing 1 file.
        let c11 = commit_file(&server, "lib/m00/f_00.txt", "step-11\n", 1_700_005_000)?;
        let c11_shallow = commit_file(
            &shallow_server,
            "lib/m00/f_00.txt",
            "shallow-step-11\n",
            1_700_005_100,
        )?;

        // Verify incremental O(1) transfer on (1) rx-only, (2) rx-shallow, (3) rx-matching!
        for (label, rx, expected_tip) in [
            ("rx-only", &rx_only, &c11),
            ("rx-shallow", &rx_shallow, &c11),
            ("rx-matching", &rx_matching, &c11_shallow),
        ] {
            let known: BTreeSet<Vec<u8>> = pack_indexes(rx)?
                .iter()
                .flat_map(|p| pack_idx_oids(p, oid_len).unwrap_or_default())
                .collect();
            let before = pack_indexes(rx)?;
            let repo = TransportRepository::discover(rx)?;
            reset_have_closure_counters();
            reset_validation_counters();
            transport::pull(
                &repo,
                None,
                None,
                PullPolicy::FastForwardOnly,
                &commit_req("pull", 1_700_005_200),
                &Options::default(),
            )?;
            let hc = have_closure_counters();
            let vc = validation_counters();
            let (new_records, overlap) = count_new_pack_records(rx, &before, &known, oid_len)?;
            assert_eq!(rev_parse(rx, "HEAD")?, *expected_tip, "{hash}/{label}");
            assert!(
                new_records <= 6,
                "{hash}/{label}: expected <= 6 pack records, got {new_records} (overlap={overlap})"
            );
            assert_eq!(
                overlap, 0,
                "{hash}/{label}: must not re-send already-packed objects"
            );
            assert_eq!(
                vc.existing_blob_checks, 0,
                "{hash}/{label}: must not rehash unchanged blobs"
            );
            assert!(
                hc.commits_visited <= 2,
                "{hash}/{label}: have_closure visited {} commits",
                hc.commits_visited
            );
            fsck_strict_full(rx)?;
        }

        // Verify (4) ghost shallow entry falsifies BOTH guards:
        // - `available.len() != previous.len()` clears `haves` (`have_closure_counters().calls == 0`)
        // - `available == previous` disables `common_tips` (`validation_counters().published == 0`)
        {
            let repo = TransportRepository::discover(&rx_ghost)?;
            reset_have_closure_counters();
            reset_validation_counters();
            transport::fetch(&repo, b"origin", &Options::default())?;
            let hc = have_closure_counters();
            let vc = validation_counters();
            assert_eq!(
                hc.calls, 0,
                "{hash}/rx-ghost: ghost boundary must clear haves before fetch"
            );
            assert_eq!(
                vc.published, 0,
                "{hash}/rx-ghost: ghost boundary must disable common_tips shortcut"
            );
            assert_eq!(rev_parse(&rx_ghost, "refs/remotes/origin/main")?, c11);
            let updated_shallow = fs::read_to_string(rx_ghost.join(".git/shallow"))?;
            assert!(
                !updated_shallow.contains(&ghost_oid),
                "{hash}/rx-ghost: ghost OID should be pruned from .git/shallow"
            );
            fsck_strict_full(&rx_ghost)?;
        }

        // Verify (5) partial/promisor shallow receiver fetches cleanly.
        {
            let repo = TransportRepository::discover(&rx_promisor)?;
            transport::fetch(&repo, b"origin", &Options::default())?;
            assert_eq!(rev_parse(&rx_promisor, "refs/remotes/origin/main")?, c11);
            fsck_strict_full(&rx_promisor)?;
        }

        // 6. Cross-boundary merge & branch below receiver's shallow cut:
        //    rx_shallow has boundary at commits[7] (depth=4 from commits[10]).
        //    Create a branch on server forked from commits[2] (BELOW commits[7]!)
        //    and merge it into main, plus advertise a separate branch pointing at commits[2].
        git(&server, &["checkout", "-q", "-b", "deep-side", &commits[2]])?;
        let side_tip = commit_file(&server, "side.txt", "from-below-cut\n", 1_700_006_000)?;
        git(&server, &["checkout", "-q", "main"])?;
        let merge_out = git_command(&server)
            .args([
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "merge-below-cut",
                "deep-side",
            ])
            .env("GIT_AUTHOR_DATE", "1700006100 +0000")
            .env("GIT_COMMITTER_DATE", "1700006100 +0000")
            .output()?;
        assert!(merge_out.status.success());
        let merge_tip = rev_parse(&server, "HEAD")?;

        {
            let repo = TransportRepository::discover(&rx_shallow)?;
            transport::pull(
                &repo,
                None,
                None,
                PullPolicy::FastForwardOnly,
                &commit_req("pull-merge", 1_700_006_200),
                &Options::default(),
            )?;
            assert_eq!(rev_parse(&rx_shallow, "HEAD")?, merge_tip);
            // Side commit and its ancestor commits[2] (below shallow cut!) must exist now.
            assert_eq!(
                rev_parse(&rx_shallow, &format!("{side_tip}^{{commit}}"))?,
                side_tip
            );
            assert_eq!(
                rev_parse(&rx_shallow, &format!("{}^{{commit}}", commits[2]))?,
                commits[2]
            );
            fsck_strict_full(&rx_shallow)?;
        }

        // 7. Sender shallower than receiver & sender-only boundary:
        //    Create a receiver with depth=6, and fetch from a server with depth=2!
        let shallower_server = root.join("shallower-server");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &shallower_server,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(2),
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
        let rx_deeper = root.join("rx-deeper");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &rx_deeper,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(6),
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
        let deeper_new = commit_file(
            &shallower_server,
            "lib/m00/f_00.txt",
            "shallower-new\n",
            1_700_007_000,
        )?;
        git(
            &rx_deeper,
            &[
                "remote",
                "set-url",
                "origin",
                shallower_server.to_str().ok_or("utf8")?,
            ],
        )?;
        {
            let repo = TransportRepository::discover(&rx_deeper)?;
            // Without --update-shallow, fetching a new boundary from a shallower server must fail.
            let refused = transport::fetch(&repo, b"origin", &Options::default());
            assert!(
                refused.is_err(),
                "{hash}: expected refusal without --update-shallow"
            );
            fsck_strict_full(&rx_deeper)?;

            // With --update-shallow, fetch succeeds and leaves receiver fsck-clean.
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    update_shallow: true,
                    ..Default::default()
                },
                &Options::default(),
            )?;
            assert_eq!(
                rev_parse(&rx_deeper, "refs/remotes/origin/main")?,
                deeper_new
            );
            fsck_strict_full(&rx_deeper)?;
        }

        // 8. Depth transitions on shallow receiver: --deepen, --depth, --unshallow.
        let rx_trans = root.join("rx-trans");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &rx_trans,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: NonZeroU32::new(2),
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
        {
            let repo = TransportRepository::discover(&rx_trans)?;
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    deepen: NonZeroU32::new(2),
                    ..Default::default()
                },
                &Options::default(),
            )?;
            fsck_strict_full(&rx_trans)?;

            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    depth: NonZeroU32::new(3),
                    ..Default::default()
                },
                &Options::default(),
            )?;
            fsck_strict_full(&rx_trans)?;

            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    unshallow: true,
                    ..Default::default()
                },
                &Options::default(),
            )?;
            assert!(
                !rx_trans.join(".git/shallow").exists(),
                "{hash}: still shallow"
            );
            fsck_strict_full(&rx_trans)?;
        }

        // 9. Empty / unrelated history fetch into shallow receiver.
        git(&server, &["checkout", "-q", "--orphan", "unrelated"])?;
        git(&server, &["rm", "-rfq", "."])?;
        let unrel_tip = commit_file(&server, "unrel.txt", "island\n", 1_700_008_000)?;
        git(&server, &["checkout", "-q", "main"])?;
        {
            let repo = TransportRepository::discover(&rx_shallow)?;
            transport::fetch_with(
                &repo,
                b"origin",
                FetchOptions {
                    refspecs: &[b"refs/heads/unrelated:refs/remotes/origin/unrelated"],
                    ..Default::default()
                },
                &Options::default(),
            )?;
            assert_eq!(
                rev_parse(&rx_shallow, "refs/remotes/origin/unrelated")?,
                unrel_tip
            );
            fsck_strict_full(&rx_shallow)?;
        }

        // 10. Local push from complete sender to shallow receiver (including cross-boundary merge!).
        let shallow_bare = root.join("shallow-bare");
        transport::clone_with(
            server.as_os_str().as_encoded_bytes(),
            &shallow_bare,
            CloneOptions {
                bare: true,
                checkout: false,
                no_hardlinks: false,
                depth: NonZeroU32::new(3),
                cut: ShallowCut::default(),
                single_branch: true,
                branch: Some(b"main"),
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            &Options::default(),
        )?;
        // Push both a fast-forward commit and a branch rooted below shallow_bare's cut.
        let ff_push = commit_file(&server, "lib/m00/f_00.txt", "push-ff\n", 1_700_009_000)?;
        let sender_repo = TransportRepository::discover(&server)?;
        let push_url = shallow_bare.as_os_str().as_encoded_bytes();
        transport::push_with(
            &sender_repo,
            Some(push_url),
            &[
                PushRef {
                    source: b"refs/heads/main",
                    destination: b"refs/heads/main",
                    force: false,
                },
                PushRef {
                    source: b"refs/heads/deep-side",
                    destination: b"refs/heads/deep-side",
                    force: false,
                },
            ],
            PushOptions::default(),
            &Options::default(),
        )?;
        assert_eq!(rev_parse(&shallow_bare, "refs/heads/main")?, ff_push);
        assert_eq!(rev_parse(&shallow_bare, "refs/heads/deep-side")?, side_tip);
        fsck_strict_full(&shallow_bare)?;
        // Confirm receiver opened by rgit sees both refs cleanly.
        let opened = Repository::discover(&shallow_bare)?;
        assert_eq!(
            opened.resolve(rgit_core::BStr::new(b"refs/heads/main"))?,
            ObjectId::from_hex(ff_push.as_bytes())?
        );
    }
    Ok(())
}
