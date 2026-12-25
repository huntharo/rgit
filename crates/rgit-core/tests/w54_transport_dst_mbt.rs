//! Seeded MBT, DST, and deterministic n/2n/4n scaling audit for native
//! `http-backend`, `upload-pack`, `receive-pack`, and `fetch-pack` (PWR-995).
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    num::NonZeroU32,
};

use rgit_core::{
    BStr, ObjectId, Repository,
    transport::{
        self, FetchPackOptions, KeepMode, Options, TransportRepository, fetch_pack,
        server::{
            self, HttpBackendEnv, Protocol, ReceiveHook, ReceiveHookCall, ReceiveHooks,
            ServiceMode, http_backend, upload_pack,
        },
    },
    write::{
        self, CommitRequest, InitOptions, ObjectFormat, RefAction, RefEdit, RefExpectation,
        RefFormat, RefLog, Signature,
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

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

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

struct NoHooks;
impl ReceiveHooks for NoHooks {
    fn enabled(&self, _: ReceiveHook) -> bool {
        false
    }
    fn run(&self, _: ReceiveHook, _: ReceiveHookCall<'_>) -> io::Result<bool> {
        Ok(true)
    }
}

fn no_hooks(_: &Repository) -> std::result::Result<Option<NoHooks>, transport::Error> {
    Ok(None)
}

fn sig(seconds: i64) -> Signature {
    Signature {
        name: b"Mbt".to_vec(),
        email: b"mbt@example.invalid".to_vec(),
        seconds,
        offset_minutes: 0,
    }
}

fn pkt(line: &str) -> Vec<u8> {
    format!("{:04x}{line}", line.len() + 4).into_bytes()
}

/// Independent specification oracle for `http-backend` HTTP status codes.
#[derive(Clone, Copy)]
struct PolicyCase {
    method: &'static str,
    path: &'static str,
    query: &'static str,
    export_all: bool,
    export_ok: bool,
    uploadpack_cfg: Option<bool>,
    receivepack_cfg: Option<bool>,
    getanyfile_cfg: Option<bool>,
    remote_user: Option<&'static str>,
    content_type: Option<&'static str>,
    content_encoding: Option<&'static str>,
}

fn oracle_status(c: PolicyCase) -> u16 {
    if !matches!(c.method, "GET" | "HEAD" | "POST") {
        return 400;
    }
    if c.path.contains("..")
        || c.path.contains("//")
        || c.path.contains('\\')
        || !c.path.starts_with('/')
    {
        return 400;
    }
    let route = if c.path.ends_with("/info/refs") {
        "info_refs"
    } else if c.path.ends_with("/git-upload-pack") {
        "upload"
    } else if c.path.ends_with("/git-receive-pack") {
        "receive"
    } else if c.path.ends_with("/HEAD") {
        "head"
    } else {
        return 404;
    };
    let method_ok = match route {
        "info_refs" | "head" => matches!(c.method, "GET" | "HEAD"),
        "upload" | "receive" => c.method == "POST",
        _ => false,
    };
    if !method_ok {
        return 400;
    }
    if !c.export_all && !c.export_ok {
        return 404;
    }
    match route {
        "head" => {
            if c.getanyfile_cfg.unwrap_or(true) {
                200
            } else {
                403
            }
        }
        "info_refs" => match c.query {
            "service=git-upload-pack" => {
                if c.uploadpack_cfg.unwrap_or(true) {
                    200
                } else {
                    403
                }
            }
            "service=git-receive-pack" => {
                let allowed = c
                    .receivepack_cfg
                    .unwrap_or_else(|| c.remote_user.is_some_and(|u| !u.is_empty()));
                if allowed { 200 } else { 403 }
            }
            "" if c.getanyfile_cfg.unwrap_or(true) => 200,
            "" => 403,
            _ => 403,
        },
        "upload" => {
            if !c.uploadpack_cfg.unwrap_or(true) {
                return 403;
            }
            if c.content_type != Some("application/x-git-upload-pack-request") {
                return 415;
            }
            if !matches!(c.content_encoding, None | Some("") | Some("identity")) {
                return 415;
            }
            200
        }
        "receive" => {
            let allowed = c
                .receivepack_cfg
                .unwrap_or_else(|| c.remote_user.is_some_and(|u| !u.is_empty()));
            if !allowed {
                return 403;
            }
            if c.content_type != Some("application/x-git-receive-pack-request") {
                return 415;
            }
            if !matches!(c.content_encoding, None | Some("") | Some("identity")) {
                return 415;
            }
            200
        }
        _ => 404,
    }
}

#[test]
fn http_backend_policy_and_route_mbt() -> Result {
    let dir = tempfile::tempdir()?;
    let srv = dir.path().join("srv");
    fs::create_dir_all(&srv)?;
    let work_dir = dir.path().join("work");
    let work = write::init(&work_dir, &InitOptions::default())?;
    fs::write(work_dir.join("seed.txt"), b"seed\n")?;
    work.add(&[BStr::new(b"seed.txt")])?;
    work.commit(&CommitRequest {
        message: b"seed\n".to_vec(),
        author: sig(1_700_000_000),
        committer: sig(1_700_000_000),
        allow_empty: false,
    })?;
    let repo_dir = srv.join("repo.git");
    transport::clone(
        work_dir.as_os_str().as_encoded_bytes(),
        &repo_dir,
        true,
        false,
        &Options::default(),
    )?;
    let base_config = fs::read(repo_dir.join("config"))?;

    let methods = ["GET", "HEAD", "POST", "PUT", "DELETE"];
    let paths = [
        "/repo.git/info/refs",
        "/repo.git/HEAD",
        "/repo.git/git-upload-pack",
        "/repo.git/git-receive-pack",
        "/repo.git/config",
        "/../repo.git/HEAD",
        "//repo.git/HEAD",
        "/repo.git\\HEAD",
    ];
    let queries = [
        "",
        "service=git-upload-pack",
        "service=git-receive-pack",
        "service=git-evil",
    ];
    let cts = [
        None,
        Some("text/plain"),
        Some("application/x-git-upload-pack-request"),
        Some("application/x-git-receive-pack-request"),
    ];
    let encodings = [None, Some("identity"), Some("br"), Some("deflate")];
    let users = [None, Some(""), Some("alice")];
    let tri = [None, Some(true), Some(false)];

    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let mut rng = SplitMix64(0x0005_4995_1234_5678);

    for step in 0..runs {
        let case = PolicyCase {
            method: methods[rng.usize(methods.len())],
            path: paths[rng.usize(paths.len())],
            query: queries[rng.usize(queries.len())],
            export_all: rng.bool(),
            export_ok: rng.bool(),
            uploadpack_cfg: tri[rng.usize(tri.len())],
            receivepack_cfg: tri[rng.usize(tri.len())],
            getanyfile_cfg: tri[rng.usize(tri.len())],
            remote_user: users[rng.usize(users.len())],
            content_type: cts[rng.usize(cts.len())],
            content_encoding: encodings[rng.usize(encodings.len())],
        };

        let export_file = repo_dir.join("git-daemon-export-ok");
        if case.export_ok {
            fs::write(&export_file, b"")?;
        } else {
            let _ = fs::remove_file(&export_file);
        }

        let mut cfg = base_config.clone();
        cfg.extend_from_slice(b"\n[http]\n");
        if let Some(v) = case.uploadpack_cfg {
            writeln!(cfg, "\tuploadpack = {v}")?;
        }
        if let Some(v) = case.receivepack_cfg {
            writeln!(cfg, "\treceivepack = {v}")?;
        }
        if let Some(v) = case.getanyfile_cfg {
            writeln!(cfg, "\tgetanyfile = {v}")?;
        }
        fs::write(repo_dir.join("config"), &cfg)?;

        let env = HttpBackendEnv {
            request_method: Some(case.method.as_bytes().to_vec()),
            project_root: Some(srv.clone()),
            export_all: case.export_all,
            path_info: Some(case.path.as_bytes().to_vec()),
            query_string: Some(case.query.as_bytes().to_vec()),
            content_type: case.content_type.map(|s| s.as_bytes().to_vec()),
            content_length: Some(b"0".to_vec()),
            http_content_encoding: case.content_encoding.map(|s| s.as_bytes().to_vec()),
            remote_user: case.remote_user.map(|s| s.as_bytes().to_vec()),
            http_git_protocol: Some(b"version=2".to_vec()),
            ..HttpBackendEnv::default()
        };
        let mut out = Vec::new();
        let actual = http_backend(&env, &mut io::empty(), &mut out, no_hooks)?;
        let expected = oracle_status(case);
        assert_eq!(
            actual.status,
            expected,
            "step={step} method={} path={} query={} export_all={} export_ok={} up={:?} rp={:?} any={:?} user={:?} ct={:?} enc={:?}",
            case.method,
            case.path,
            case.query,
            case.export_all,
            case.export_ok,
            case.uploadpack_cfg,
            case.receivepack_cfg,
            case.getanyfile_cfg,
            case.remote_user,
            case.content_type,
            case.content_encoding
        );
    }
    Ok(())
}

#[test]
fn fetch_pack_and_server_roundtrip_mbt() -> Result {
    let mut rng = SplitMix64(0x995_feed_beef);
    let axes = [
        (ObjectFormat::Sha1, RefFormat::Files),
        (ObjectFormat::Sha1, RefFormat::Reftable),
        (ObjectFormat::Sha256, RefFormat::Files),
        (ObjectFormat::Sha256, RefFormat::Reftable),
    ];

    for (idx, &(hash, ref_fmt)) in axes.iter().enumerate() {
        let dir = tempfile::tempdir()?;
        let src_path = dir.path().join("src");
        let work = write::init_with_ref_format(
            &src_path,
            &InitOptions {
                object_format: hash,
                bare: false,
                initial_branch: b"main".to_vec(),
            },
            ref_fmt,
        )?;
        let mut model: BTreeMap<Vec<u8>, ObjectId> = BTreeMap::new();
        let mut tips = Vec::new();
        for c in 0..4 {
            let name = format!("f{c}.txt");
            fs::write(
                src_path.join(&name),
                format!("axis={idx} commit={c} r={}\n", rng.next_u64()),
            )?;
            work.add(&[BStr::new(name.as_bytes())])?;
            let id = work
                .commit(&CommitRequest {
                    message: format!("commit {c}\n").into_bytes(),
                    author: sig(1_700_000_000 + c * 60),
                    committer: sig(1_700_000_000 + c * 60),
                    allow_empty: false,
                })?
                .id;
            tips.push(id);
        }
        model.insert(b"refs/heads/main".to_vec(), *tips.last().ok_or("tips")?);

        let log = RefLog {
            committer: sig(1_700_000_999),
            message: b"mbt ref setup".to_vec(),
        };
        let srv_repo = server::open(&src_path)?;
        let mut extra_edits = Vec::new();
        for b in 0..3 {
            let tip = tips[rng.usize(tips.len())];
            let rname = format!("refs/heads/topic-{b}").into_bytes();
            model.insert(rname.clone(), tip);
            extra_edits.push(RefEdit {
                name: rname,
                action: RefAction::Set(tip),
                expected: RefExpectation::MustNotExist,
            });
        }
        srv_repo.edit_refs(&extra_edits, &log, || Ok(true))?;

        // Verify upload_pack v2 ls-refs matches model exactly.
        let mut req = Vec::new();
        req.extend(pkt("command=ls-refs\n"));
        req.extend(b"0001");
        req.extend(pkt("symrefs\n"));
        req.extend(b"0000");
        let mut ls_out = Vec::new();
        upload_pack(
            &srv_repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut req.as_slice(),
            &mut ls_out,
        )?;
        let ls_text = String::from_utf8_lossy(&ls_out);
        for (name, oid) in &model {
            let needle = format!("{oid} {}", String::from_utf8_lossy(name));
            assert!(ls_text.contains(&needle), "missing {needle} in ls-refs");
        }

        // Verify fetch_pack retrieves exact subset and full --all into fresh destination.
        let dst_path = dir.path().join("dst");
        write::init_with_ref_format(
            &dst_path,
            &InitOptions {
                object_format: hash,
                bare: false,
                initial_branch: b"main".to_vec(),
            },
            ref_fmt,
        )?;
        let dst = TransportRepository::discover(&dst_path)?;
        let keep = if rng.bool() {
            KeepMode::Keep
        } else {
            KeepMode::LockPack
        };
        let depth = if rng.bool() { NonZeroU32::new(2) } else { None };
        let outcome = fetch_pack(
            &dst,
            src_path.as_os_str().as_encoded_bytes(),
            &FetchPackOptions {
                all: true,
                depth,
                keep,
                ..FetchPackOptions::default()
            },
            &Options::default(),
        )?;
        let got: BTreeMap<Vec<u8>, ObjectId> = outcome
            .refs
            .into_iter()
            .filter(|(_, name)| name != b"HEAD")
            .map(|(oid, name)| (name, oid))
            .collect();
        assert_eq!(
            got, model,
            "axis={idx} fetch-pack refs diverged from oracle"
        );
        assert!(outcome.pack_hash.is_some());
        assert!(outcome.keep_path.as_ref().is_some_and(|p| p.exists()));
    }
    Ok(())
}

#[test]
fn http_backend_and_fetch_pack_scaling_audit() -> Result {
    let measure = |n: usize| -> Result<(usize, usize)> {
        let dir = tempfile::tempdir()?;
        let srv = dir.path().join("srv");
        fs::create_dir_all(&srv)?;
        let src = dir.path().join("src");
        let work = write::init(&src, &InitOptions::default())?;
        let tip = work
            .commit(&CommitRequest {
                message: b"seed\n".to_vec(),
                author: sig(1_700_000_000),
                committer: sig(1_700_000_000),
                allow_empty: true,
            })?
            .id;
        let bare = srv.join("scale.git");
        transport::clone(
            src.as_os_str().as_encoded_bytes(),
            &bare,
            true,
            false,
            &Options::default(),
        )?;
        let repo = server::open(&bare)?;
        let mut explicit_refs = Vec::with_capacity(n);
        let edits: Vec<_> = (0..n)
            .map(|i| {
                let name = format!("refs/heads/r{i:04}").into_bytes();
                explicit_refs.push(name.clone());
                RefEdit {
                    name,
                    action: RefAction::Set(tip),
                    expected: RefExpectation::MustNotExist,
                }
            })
            .collect();
        let log = RefLog {
            committer: sig(1_700_000_999),
            message: b"scale ref setup".to_vec(),
        };
        repo.edit_refs(&edits, &log, || Ok(true))?;

        transport::reset_server_transfer_work_counters();
        let mut cgi_out = Vec::new();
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
            &mut cgi_out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);

        let dst = dir.path().join("dst");
        write::init(&dst, &InitOptions::default())?;
        let dst_repo = TransportRepository::discover(&dst)?;
        // Pass n explicit refs (all: false) so quadratic O(k * n) ref lookup
        // would explode by ~16x across n -> 4n and immediately fail this oracle.
        let fp = fetch_pack(
            &dst_repo,
            bare.as_os_str().as_encoded_bytes(),
            &FetchPackOptions {
                all: false,
                refs: &explicit_refs,
                ..FetchPackOptions::default()
            },
            &Options::default(),
        )?;
        assert_eq!(fp.refs.len(), n);
        let counters = transport::server_transfer_work_counters();
        Ok((
            counters.upload_advertised_refs,
            counters.fetch_pack_ref_scans,
        ))
    };

    let (a1, s1) = measure(25)?;
    let (a2, s2) = measure(50)?;
    let (a4, s4) = measure(100)?;
    assert!(
        a2 > a1 && a4 > a2 && a4 < a1 * 5,
        "non-linear CGI advertisement work: {a1}, {a2}, {a4}"
    );
    assert!(
        s2 > s1 && s4 > s2 && s4 < s1 * 5,
        "non-linear fetch-pack explicit ref selection work: {s1}, {s2}, {s4}"
    );
    Ok(())
}
