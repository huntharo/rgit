//! Script both discovery and transfer through the normal SSH stream adapter.
//! No network, wall-clock scheduling, or shared cancellation state.
use super::{
    Cancellation, Error, Options, PushRef, SshRunner, SshService, SshSession, SshSettings,
    SshTarget, TransportRepository,
    client::Connection,
    fetch, push,
    quarantine::{Quarantine, Validation},
};
use crate::{
    ObjectId,
    fsx::{Anchor, Root},
    store::{Error as StoreError, loose::checksum, pack::index_stream},
    write::{self, CommitRequest, Signature, object::compress_at},
};
use rgit_kernel::oid::{HashKind::Sha1, Oid};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Script {
    bytes: Vec<u8>,
    cancel_at: Option<u64>,
}

struct Stream {
    input: Cursor<Vec<u8>>,
    cancel_at: Option<u64>,
    cancel: Cancellation,
}

impl SshRunner for Script {
    fn open(
        &self,
        _: &SshTarget,
        _: SshService,
        _: &SshSettings,
        cancel: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        Ok(Box::new(Stream {
            input: Cursor::new(self.bytes.clone()),
            cancel_at: self.cancel_at,
            cancel: cancel.clone(),
        }))
    }
}

impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        // Fragment even the four-byte prefixes.
        let n = bytes.len().min(3);
        let count = self.input.read(&mut bytes[..n])?;
        if self.cancel_at.is_some_and(|at| self.input.position() >= at) {
            self.cancel.cancel();
        }
        Ok(count)
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SshSession for Stream {
    fn finish(self: Box<Self>) -> io::Result<()> {
        Ok(())
    }
}

fn options(bytes: Vec<u8>, cancel_at: Option<u64>) -> Options {
    Options {
        ssh_runner: Some(Box::new(Script { bytes, cancel_at })),
        ..Options::default()
    }
}

fn fixture(root: &Path) -> Result<TransportRepository> {
    let repo = write::init(root, &Default::default())?;
    let author = Signature {
        name: b"Fixture".to_vec(),
        email: b"dst@example.invalid".to_vec(),
        seconds: 1700000000,
        offset_minutes: 0,
    };
    repo.commit(&CommitRequest {
        message: b"seed\n".to_vec(),
        author: author.clone(),
        committer: author,
        allow_empty: true,
    })?;
    fs::OpenOptions::new().append(true).open(root.join(".git/config"))?.write_all(
        b"\n[remote \"origin\"]\n\turl = ssh://example.invalid/repo\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
    )?;
    fs::write(root.join(".git/FETCH_HEAD"), b"prior fetch\n")?;
    fs::write(root.join(".git/refs/heads/foreign.lock"), b"busy")?;
    Ok(TransportRepository::discover(root)?)
}

fn snapshot(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut bytes = BTreeMap::new();
    for e in fs::read_dir(root)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            assert!(
                !e.file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-quarantine-")
            );
            bytes.extend(snapshot(&e.path())?);
        } else {
            bytes.insert(e.path(), fs::read(e.path())?);
        }
    }
    Ok(bytes)
}

fn pkt(out: &mut Vec<u8>, data: &[u8]) {
    out.extend(format!("{:04x}", 4 + data.len()).as_bytes());
    out.extend(data);
}

fn object_id(kind: &str, bytes: &[u8]) -> Result<Oid> {
    let header = format!("{kind} {}\0", bytes.len());
    Ok(checksum(Sha1, header.as_bytes().chain(bytes))?)
}

fn pack(count: u32) -> Vec<u8> {
    let mut bytes = b"PACK\0\0\0\x02".to_vec();
    bytes.extend(count.to_be_bytes());
    bytes
}

fn seal(mut bytes: Vec<u8>) -> Result<Vec<u8>> {
    let digest = checksum(Sha1, bytes.as_slice())?;
    bytes.extend(digest.as_bytes());
    Ok(bytes)
}

fn record(out: &mut Vec<u8>, kind: u8, bytes: &[u8]) -> Result {
    let len = bytes.len();
    assert!(len < 2048);
    out.push((kind << 4) | (len as u8 & 15) | if len >= 16 { 128 } else { 0 });
    if len >= 16 {
        out.push((len >> 4) as u8);
    }
    compress_at(out, &[], bytes, 1)?;
    Ok(())
}

// Counts 1 and 2 retain the same advertised commit, omitting only the
// reachable tree or blob. Every prefix has a correct object count and digest.
fn history(count: u32) -> Result<(ObjectId, Vec<u8>)> {
    let blob = b"remote\n";
    let mut tree = b"100644 a\0".to_vec();
    tree.extend(object_id("blob", blob)?.as_bytes());
    let tree_id = ObjectId::from(object_id("tree", &tree)?);
    let who = "Test <test@example.invalid> 1700000000 +0000";
    let commit = format!("tree {tree_id}\nauthor {who}\ncommitter {who}\n\nremote\n");
    let mut bytes = pack(count);
    record(&mut bytes, 1, commit.as_bytes())?;
    if count >= 2 {
        record(&mut bytes, 2, &tree)?;
    }
    if count >= 3 {
        record(&mut bytes, 3, blob)?;
    }
    Ok((object_id("commit", commit.as_bytes())?.into(), seal(bytes)?))
}

fn deltas(by_ref: bool) -> Result<Vec<u8>> {
    let mut bytes = pack(66);
    let mut previous = bytes.len();
    record(&mut bytes, 3, &[0])?;
    for n in 1..=65u8 {
        let start = bytes.len();
        if by_ref {
            bytes.push(0x74);
            bytes.extend(object_id("blob", &[n - 1])?.as_bytes());
        } else {
            let distance = u8::try_from(start - previous)?;
            assert!(distance < 128);
            bytes.extend([0x64, distance]);
        }
        // A one-byte source and result, one literal insert, unique per step.
        compress_at(&mut bytes, &[], &[1, 1, 1, n], 1)?;
        previous = start;
    }
    seal(bytes)
}

fn response(tip: ObjectId, pack: &[u8]) -> (Vec<u8>, u64) {
    let mut bytes = Vec::new();
    pkt(
        &mut bytes,
        format!("{tip} refs/heads/incoming\0side-band-64k ofs-delta\n").as_bytes(),
    );
    bytes.extend(b"0000");
    pkt(&mut bytes, b"NAK\n");
    pkt(&mut bytes, &[&[1], &pack[..12]].concat());
    let cut = bytes.len() as u64;
    pkt(&mut bytes, &[&[1], &pack[12..]].concat());
    bytes.extend(b"0000");
    (bytes, cut)
}

#[test]
fn faulted_fetch_discards_every_private_byte() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = fixture(root)?;
    let before = snapshot(root)?;
    let (tip, valid) = history(3)?;
    let (reply, cut) = response(tip, &valid);
    let reject = |input: Vec<u8>, cancel| -> Result<Error> {
        let err = fetch(&repo, b"origin", &options(input, cancel))
            .err()
            .ok_or("fault accepted")?;
        assert_eq!(snapshot(root)?, before, "{err:?}");
        Ok(err)
    };
    let fragment = |tail: &[u8]| [&reply[..cut as usize], tail].concat();
    // Truncate the next header, the body and the terminating flush.
    for end in [cut as usize + 2, cut as usize + 8, reply.len() - 1] {
        let err = reject(reply[..end].to_vec(), None)?;
        assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
    }
    for header in [b"zzzz", b"0003"] {
        assert!(matches!(reject(fragment(header), None)?, Error::Framing(_)));
    }
    assert!(matches!(
        reject(reply.clone(), Some(cut))?,
        Error::Cancelled
    ));
    let mut corrupt = valid.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 1;
    let pack_fault = |bytes: &[u8]| reject(response(tip, bytes).0, None);
    assert!(
        matches!(pack_fault(&corrupt)?, Error::Store(e) if matches!(*e, StoreError::Checksum("received pack")))
    );
    for by_ref in [false, true] {
        assert!(
            matches!(pack_fault(&deltas(by_ref)?)?, Error::Store(e) if matches!(*e, StoreError::Limit("pack delta depth")))
        );
    }
    // Each delta would reconstruct the one-byte blob needed by the other.
    let mut cycle = pack(2);
    for n in [0, 1] {
        cycle.push(0x74);
        cycle.extend(object_id("blob", &[1 - n])?.as_bytes());
        compress_at(&mut cycle, &[], &[1, 1, 1, n], 1)?;
    }
    let err = pack_fault(&seal(cycle)?)?;
    assert!(matches!(err, Error::Store(e)
        if matches!(*e, StoreError::Malformed("cyclic or missing pack delta base"))));
    for count in [1, 2] {
        assert!(matches!(
            pack_fault(&history(count)?.1)?,
            Error::Protocol("pack object points to a missing or mistyped object")
        ));
    }
    // Prove the adapter, advertisement, object identities and refspec reach publication.
    fetch(&repo, b"origin", &options(reply, None))?;
    assert_eq!(
        fs::read_to_string(root.join(".git/refs/remotes/origin/incoming"))?.trim(),
        tip.to_string()
    );
    Ok(())
}

#[test]
fn bad_record_crc_is_rejected_with_a_valid_index_digest() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fixture(root)?;
    let before = snapshot(root)?;
    let objects = Anchor::open(&root.join(".git"), Root::CommonDir)?.sub(b"objects")?;
    {
        let q = Quarantine::new(&objects)?;
        let (tip, bytes) = history(3)?;
        q.create_pack()?.write_all(&bytes)?;
        // A wire pack has no CRC table. Exercise the indexed transfer path.
        let mut index = index_stream(q.open_pack()?, Sha1, || Ok(()))?.index;
        index[8 + 256 * 4 + 3 * 20] ^= 1;
        index.truncate(index.len() - 20);
        let error = q
            .validate_indexed(
                Sha1,
                seal(index)?,
                Validation {
                    required: &[],
                    optional: &[],
                    boundaries: &Default::default(),
                    previous: &Default::default(),
                    destination: None,
                    filter: None,
                    follow_seed_tags: false,
                    common_tips: None,
                    wants: &[tip.oid()].into(),
                    ancestry: None,
                },
                &Cancellation::default(),
                false,
            )
            .err()
            .ok_or("bad CRC accepted")?;
        assert!(
            error.to_string().contains("pack entry checksum"),
            "{error:?}"
        );
        assert!(q.anchor()?.lstat(b"index")?.is_none());
    }
    assert_eq!(snapshot(root)?, before);
    Ok(())
}

#[test]
fn partial_push_report_and_redirect_downgrade_cannot_publish() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = fixture(root)?;
    let before = snapshot(root)?;
    let mut bytes = Vec::new();
    pkt(
        &mut bytes,
        format!("{} capabilities^{{}}\0report-status\n", "0".repeat(40)).as_bytes(),
    );
    bytes.extend(b"0000");
    pkt(&mut bytes, b"unpack ok\n");
    pkt(&mut bytes, b"ok refs/heads/one\n");
    let refs = [b"refs/heads/one", b"refs/heads/two"].map(|destination| PushRef {
        source: b"refs/heads/master",
        destination,
        force: false,
    });
    for tail in [b"00".as_slice(), b"0000"] {
        let result = push(
            &repo,
            b"origin",
            &refs,
            &options([bytes.as_slice(), tail].concat(), None),
        );
        if tail == b"0000" {
            assert!(
                matches!(
                    result,
                    Err(Error::Protocol("incomplete remote ref acknowledgments"))
                ),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result,Err(Error::Io(ref e)) if e.kind()==io::ErrorKind::UnexpectedEof),
                "{result:?}"
            );
        }
        assert_eq!(snapshot(root)?, before);
    }
    let opts = Options::default();
    let Connection::Http(mut client) =
        Connection::new(b"https://example.invalid/repo", None, &opts, Some(&repo.0))?
    else {
        return Err("expected HTTP".into());
    };
    let route = "/info/refs?service=git-upload-pack";
    let url = format!("https://example.invalid/repo{route}");
    assert!(matches!(
        client.redirect(&url, &url.replacen("https:", "http:", 1), route, false),
        Err(Error::Protocol(
            "redirect must preserve origin and use discovery"
        ))
    ));
    assert_eq!(
        client.redirect(&url, &format!("/other{route}"), route, false)?,
        format!("https://example.invalid/other{route}")
    );
    assert_eq!(snapshot(root)?, before);
    // A complete response may still contain genuine per-ref rejections.
    pkt(&mut bytes, b"ng refs/heads/two declined\n");
    bytes.extend(b"0000");
    let outcome = push(&repo, b"origin", &refs, &options(bytes, None))?;
    assert_eq!(
        outcome.refs[refs[0].destination],
        super::PushStatus::Accepted
    );
    assert!(matches!(
        outcome.refs[refs[1].destination],
        super::PushStatus::Rejected(_)
    ));
    let tracking = root.join(".git/refs/remotes/origin");
    assert_eq!(
        fs::read(tracking.join("one"))?,
        fs::read(root.join(".git/refs/heads/master"))?
    );
    assert!(!tracking.join("two").exists());
    Ok(())
}

#[test]
fn faulted_thin_pack_missing_base_and_fetch_pack_mid_pack_truncation() -> Result {
    use super::{FetchPackOptions, KeepMode, fetch_pack};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = fixture(root)?;
    let before = snapshot(root)?;
    let (tip, valid) = history(3)?;

    // Build a thin pack containing only a REF_DELTA against a missing base OID.
    let missing_base = object_id("blob", b"not-present-anywhere")?;
    let mut thin_missing = pack(1);
    thin_missing.push(0x74); // OBJ_REF_DELTA, size 4
    thin_missing.extend(missing_base.as_bytes());
    compress_at(&mut thin_missing, &[], &[1, 1, 1, 42], 1)?;
    let thin_missing = seal(thin_missing)?;

    // Wrap in v2 ls-refs + fetch response for fetch-pack over in-memory SSH script.
    let mut v2_ad = Vec::new();
    pkt(&mut v2_ad, b"version 2\n");
    pkt(&mut v2_ad, b"ls-refs=unborn\n");
    pkt(&mut v2_ad, b"fetch=shallow wait-for-done\n");
    pkt(&mut v2_ad, b"object-format=sha1\n");
    v2_ad.extend(b"0000");

    let mut v2_ls = Vec::new();
    pkt(
        &mut v2_ls,
        format!("{tip} refs/heads/incoming\n").as_bytes(),
    );
    v2_ls.extend(b"0000");

    let make_v2_fetch = |pack_bytes: &[u8], truncate_at: Option<usize>| -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend(&v2_ad);
        buf.extend(&v2_ls);
        pkt(&mut buf, b"packfile\n");
        let mid = pack_bytes.len().min(16);
        pkt(&mut buf, &[&[1], &pack_bytes[..mid]].concat());
        pkt(&mut buf, &[&[1], &pack_bytes[mid..]].concat());
        buf.extend(b"0000");
        if let Some(end) = truncate_at {
            buf.truncate(end);
        }
        buf
    };

    // 1. Thin pack with missing base must fail and leave zero quarantine or pack artifacts.
    let thin_stream = make_v2_fetch(&thin_missing, None);
    let err = fetch_pack(
        &repo,
        b"ssh://example.invalid/repo",
        &FetchPackOptions {
            refs: &[b"refs/heads/incoming".to_vec()],
            thin: true,
            keep: KeepMode::Keep,
            ..FetchPackOptions::default()
        },
        &options(thin_stream, None),
    )
    .err()
    .ok_or("thin pack with missing base must fail")?;
    assert_eq!(
        snapshot(root)?,
        before,
        "leaked state after thin-pack error: {err:?}"
    );

    // 2. Mid-pack truncation and early EOF during fetch-pack leave zero artifacts.
    let full_v2 = make_v2_fetch(&valid, None);
    for cut in [
        v2_ad.len() - 2,
        v2_ad.len() + v2_ls.len() + 6,
        full_v2.len() - 15,
        full_v2.len() - 2,
    ] {
        let truncated = full_v2[..cut].to_vec();
        assert!(
            fetch_pack(
                &repo,
                b"ssh://example.invalid/repo",
                &FetchPackOptions {
                    refs: &[b"refs/heads/incoming".to_vec()],
                    keep: KeepMode::LockPack,
                    ..FetchPackOptions::default()
                },
                &options(truncated, None),
            )
            .is_err(),
            "cut at {cut} must fail"
        );
        assert_eq!(snapshot(root)?, before, "leaked state after cut at {cut}");
    }

    // 3. Corrupt pkt-line header mid-packfile section leaves zero artifacts.
    let mut corrupt_pkt = Vec::new();
    corrupt_pkt.extend(&v2_ad);
    corrupt_pkt.extend(&v2_ls);
    pkt(&mut corrupt_pkt, b"packfile\n");
    corrupt_pkt.extend(b"ZZZZ");
    assert!(matches!(
        fetch_pack(
            &repo,
            b"ssh://example.invalid/repo",
            &FetchPackOptions {
                refs: &[b"refs/heads/incoming".to_vec()],
                keep: KeepMode::Keep,
                ..FetchPackOptions::default()
            },
            &options(corrupt_pkt, None),
        ),
        Err(Error::Framing(_))
    ));
    assert_eq!(snapshot(root)?, before);

    // 4. Uncorrupted stream succeeds, installs pack + .keep, and leaves refs untouched.
    let outcome = fetch_pack(
        &repo,
        b"ssh://example.invalid/repo",
        &FetchPackOptions {
            refs: &[b"refs/heads/incoming".to_vec()],
            keep: KeepMode::LockPack,
            ..FetchPackOptions::default()
        },
        &options(full_v2, None),
    )?;
    assert_eq!(outcome.refs, vec![(tip, b"refs/heads/incoming".to_vec())]);
    assert!(outcome.keep_path.as_ref().is_some_and(|p| p.exists()));
    assert!(!root.join(".git/refs/heads/incoming").exists());
    Ok(())
}

#[test]
fn server_scaling_n_2n_4n_linear_probe() -> Result {
    use super::server::{
        HttpBackendEnv, Protocol, ReceiveHook, ReceiveHookCall, ReceiveHooks, ServiceMode,
        http_backend, upload_pack,
    };

    struct NoHooks;
    impl ReceiveHooks for NoHooks {
        fn enabled(&self, _: ReceiveHook) -> bool {
            false
        }
        fn run(&self, _: ReceiveHook, _: ReceiveHookCall<'_>) -> io::Result<bool> {
            Ok(true)
        }
    }

    let measure = |n: usize| -> Result<usize> {
        let dir = tempfile::tempdir()?;
        let srv = dir.path().join("srv");
        fs::create_dir_all(&srv)?;
        let repo_path = srv.join("scale.git");
        let work = write::init(&dir.path().join("work"), &Default::default())?;
        let sig = Signature {
            name: b"Scale".to_vec(),
            email: b"scale@example.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        let tip = work
            .commit(&CommitRequest {
                message: b"seed\n".to_vec(),
                author: sig.clone(),
                committer: sig,
                allow_empty: true,
            })?
            .id;
        super::clone(
            dir.path().join("work").as_os_str().as_encoded_bytes(),
            &repo_path,
            true,
            false,
            &Options::default(),
        )?;
        let repo = super::server::open(&repo_path)?;
        // Create n branches in the bare repo.
        let edits: Vec<_> = (0..n)
            .map(|i| write::RefEdit {
                name: format!("refs/heads/b{i:04}").into_bytes(),
                action: write::RefAction::Set(tip),
                expected: write::RefExpectation::MustNotExist,
            })
            .collect();
        repo.publish_transport_refs(&edits, false, || Ok(()))?;

        // Measure deterministic algorithmic work counters across GET /info/refs (v0) + v2 ls-refs.
        super::reset_server_transfer_work_counters();
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(srv),
                export_all: true,
                path_info: Some(b"/scale.git/info/refs".to_vec()),
                query_string: Some(b"service=git-upload-pack".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            |_| Ok(Some(NoHooks)),
        )?;
        assert_eq!(resp.status, 200);
        let mut v2_req = Vec::new();
        pkt(&mut v2_req, b"command=ls-refs\n");
        v2_req.extend(b"0001");
        pkt(&mut v2_req, b"symrefs\n");
        v2_req.extend(b"0000");
        let mut v2_out = Vec::new();
        upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut v2_req.as_slice(),
            &mut v2_out,
        )?;
        let c = super::server_transfer_work_counters();
        Ok(c.upload_advertised_refs + c.upload_ls_refs_steps)
    };

    let w1 = measure(25)?;
    let w2 = measure(50)?;
    let w4 = measure(100)?;
    // Verify linear algorithmic work growth across n / 2n / 4n (strictly subquadratic: w4/w1 < 5).
    assert!(
        w2 > w1 && w4 > w2 && w4 < w1 * 5,
        "unexpected non-linear scaling: n={w1}, 2n={w2}, 4n={w4}"
    );
    Ok(())
}
