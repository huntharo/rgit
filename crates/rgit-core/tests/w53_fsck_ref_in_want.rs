//! In-process MBT, DST, and scaling verification for Protocol v2 `ref-in-want`
//! and `uploadpack.hideRefs` / `transfer.hideRefs` (PWR-992).
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::Path,
};

use rgit_core::{
    Repository,
    transport::server::{self, Protocol, ServiceMode},
    write::{
        self, CommitRequest, InitOptions, ObjectFormat, RefAction, RefEdit, RefExpectation,
        RefFormat, RefLog, Signature,
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn pkt(line: &str) -> Vec<u8> {
    format!("{:04x}{line}", line.len() + 4).into_bytes()
}

fn decode_pkt_lines(mut bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut lines = Vec::new();
    while bytes.len() >= 4 {
        let len = usize::from_str_radix(std::str::from_utf8(&bytes[..4])?, 16)?;
        if len == 0 {
            lines.push(b"0000".to_vec());
            bytes = &bytes[4..];
        } else if len == 1 {
            lines.push(b"0001".to_vec());
            bytes = &bytes[4..];
        } else if len == 2 {
            lines.push(b"0002".to_vec());
            bytes = &bytes[4..];
        } else {
            let body = bytes
                .get(4..len)
                .ok_or("truncated packet in upload-pack response")?;
            lines.push(body.to_vec());
            bytes = &bytes[len..];
        }
    }
    Ok(lines)
}

fn init_repo(root: &Path, hash: ObjectFormat, refs: RefFormat) -> Result<Vec<String>> {
    let repo = write::init_with_ref_format(
        root,
        &InitOptions {
            object_format: hash,
            bare: false,
            initial_branch: b"main".to_vec(),
        },
        refs,
    )?;
    let sig = Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_700_000_000,
        offset_minutes: 0,
    };
    let mut oids = Vec::new();
    for i in 0..3 {
        let out = repo.commit(&CommitRequest {
            message: format!("commit-{i}\n").into_bytes(),
            author: sig.clone(),
            committer: sig.clone(),
            allow_empty: true,
        })?;
        oids.push(out.id.to_string());
    }
    Ok(oids)
}

fn oracle_hidden(rules: &[&str], name: &str) -> bool {
    for &rule in rules.iter().rev() {
        let (allow, rest) = match rule.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, rule),
        };
        let prefix = rest.strip_prefix('^').unwrap_or(rest).trim_end_matches('/');
        if prefix.is_empty() {
            continue;
        }
        if let Some(tail) = name.strip_prefix(prefix)
            && (tail.is_empty() || tail.starts_with('/'))
        {
            return !allow;
        }
    }
    false
}

#[test]
fn upload_pack_v2_ref_in_want_and_hide_refs_mbt() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32);
    let candidate_refs = [
        "refs/heads/main",
        "refs/heads/priv/a",
        "refs/heads/priv/b",
        "refs/heads/priv/pub/ok",
        "refs/heads/foo",
        "refs/heads/foobar",
        "refs/tags/v1",
    ];
    let rule_pool = [
        ("transfer", "refs/heads/priv"),
        ("uploadpack", "!refs/heads/priv/pub"),
        ("uploadpack", "refs/heads/foo"),
        ("transfer", "refs/heads/priv/pub/ok"),
        ("uploadpack", "!refs/heads/priv/a"),
        ("transfer", "refs/tags/"),
        ("uploadpack", "!refs/tags/v1"),
    ];
    let mut succeeded = 0usize;
    let mut rejected = 0usize;
    for seed in 1..=runs {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = || -> u64 {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let hash = if next() & 1 == 0 {
            ObjectFormat::Sha1
        } else {
            ObjectFormat::Sha256
        };
        let ref_fmt = if (next() >> 1) & 1 == 0 {
            RefFormat::Files
        } else {
            RefFormat::Reftable
        };
        let hash_name = match hash {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        };
        let dir = tempfile::tempdir()?;
        let oids = init_repo(dir.path(), hash, ref_fmt)?;
        let repo_w = Repository::discover_history(dir.path())?;
        let mut ref_oids = BTreeMap::new();
        ref_oids.insert("HEAD".to_owned(), oids[2].clone());
        ref_oids.insert("refs/heads/main".to_owned(), oids[2].clone());
        let mut edits = Vec::new();
        for (idx, name) in candidate_refs.iter().enumerate().skip(1) {
            let oid = &oids[idx % oids.len()];
            let id = rgit_core::ObjectId::from_hex(oid.as_bytes())?;
            edits.push(RefEdit {
                name: name.as_bytes().to_vec(),
                action: RefAction::Set(id),
                expected: RefExpectation::Any,
            });
            ref_oids.insert((*name).to_owned(), oid.clone());
        }
        let log = RefLog {
            committer: Signature {
                name: b"Test".to_vec(),
                email: b"test@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            },
            message: b"mbt ref setup".to_vec(),
        };
        repo_w.edit_refs(&edits, &log, || Ok(true))?;
        let allow_ref_in_want = (next() % 5) != 0;
        let rule_count = (next() % 4) as usize;
        let mut chosen_rules = Vec::new();
        let mut cfg_append = format!(
            "\n[uploadpack]\n\tallowRefInWant = {}\n",
            if allow_ref_in_want { "true" } else { "false" }
        );
        for _ in 0..rule_count {
            let (sec, rule) = rule_pool[(next() as usize) % rule_pool.len()];
            cfg_append.push_str(&format!("[{sec}]\n\thideRefs = {rule}\n"));
            chosen_rules.push(rule);
        }
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))?
            .write_all(cfg_append.as_bytes())?;

        let srv = server::open(dir.path())?;
        // 1. Check capability advertisement.
        let mut ad = Vec::new();
        server::upload_pack(
            &srv,
            Protocol::V2,
            ServiceMode::Advertise,
            &mut std::io::empty(),
            &mut ad,
        )?;
        let ad_text = String::from_utf8(ad)?;
        assert_eq!(ad_text.contains("ref-in-want"), allow_ref_in_want);

        // 2. Check ls-refs matches our independent visibility oracle.
        let mut ls_req = pkt("command=ls-refs\n");
        ls_req.extend(pkt(&format!("object-format={hash_name}\n")));
        ls_req.extend(b"00010000");
        let mut ls_out = Vec::new();
        server::upload_pack(
            &srv,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut ls_req.as_slice(),
            &mut ls_out,
        )?;
        let expected_visible: BTreeSet<String> = ref_oids
            .keys()
            .filter(|name| !oracle_hidden(&chosen_rules, name))
            .cloned()
            .collect();
        let mut actual_visible = BTreeSet::new();
        for pkt_line in decode_pkt_lines(&ls_out)? {
            if pkt_line == b"0000" {
                break;
            }
            let text = String::from_utf8(pkt_line)?;
            let name = text
                .trim_end_matches('\n')
                .split_whitespace()
                .nth(1)
                .ok_or("malformed ls-refs row")?;
            actual_visible.insert(name.to_owned());
        }
        assert_eq!(
            actual_visible, expected_visible,
            "seed={seed} rules={chosen_rules:?}"
        );

        // 3. Pick 1..=3 want-ref targets (sometimes hidden, missing, or invalid).
        let want_count = 1 + (next() % 3) as usize;
        let mut want_names = Vec::new();
        let mut want_set = BTreeSet::new();
        let mut expect_ok = allow_ref_in_want;
        for _ in 0..want_count {
            let pick = next() % 10;
            let name = if pick == 0 {
                "refs/heads/does-not-exist"
            } else if pick == 1 {
                "../invalid"
            } else if pick == 2 {
                "HEAD"
            } else {
                candidate_refs[(next() as usize) % candidate_refs.len()]
            };
            want_names.push(name);
            if !expected_visible.contains(name) || !want_set.insert(name) {
                expect_ok = false;
            }
        }
        let mut req = pkt("command=fetch\n");
        req.extend(pkt(&format!("object-format={hash_name}\n")));
        req.extend(b"0001");
        req.extend(pkt("no-progress\n"));
        for name in &want_names {
            req.extend(pkt(&format!("want-ref {name}\n")));
        }
        req.extend(pkt("done\n"));
        req.extend(b"0000");

        let mut resp = Vec::new();
        let result = server::upload_pack(
            &srv,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut req.as_slice(),
            &mut resp,
        );
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "seed={seed} allow={allow_ref_in_want} rules={chosen_rules:?} wants={want_names:?} res={result:?}"
        );
        if expect_ok {
            succeeded += 1;
            let mut expected_wanted = pkt("wanted-refs\n");
            for name in &want_set {
                let oid = &ref_oids[*name];
                expected_wanted.extend(pkt(&format!("{oid} {name}\n")));
            }
            expected_wanted.extend(b"0001");
            expected_wanted.extend(pkt("packfile\n"));
            assert!(
                resp.starts_with(&expected_wanted),
                "seed={seed} wanted-refs prefix mismatch"
            );
        } else {
            rejected += 1;
            let text = String::from_utf8_lossy(&resp);
            assert!(text.contains("ERR "), "seed={seed}: {text}");
            assert!(!text.contains("wanted-refs") && !text.contains("packfile"));
        }
    }
    assert!(succeeded >= 5 && rejected >= 5, "{succeeded} {rejected}");
    Ok(())
}

#[test]
fn upload_pack_v2_ref_in_want_scaling_with_refs_and_hide_rules() -> Result {
    let measure = |n: usize| -> Result<usize> {
        let dir = tempfile::tempdir()?;
        let oids = init_repo(dir.path(), ObjectFormat::Sha1, RefFormat::Files)?;
        let tip = rgit_core::ObjectId::from_hex(oids[2].as_bytes())?;
        let repo_w = Repository::discover_history(dir.path())?;
        let mut req = pkt("command=fetch\n");
        req.extend(pkt("object-format=sha1\n"));
        req.extend(b"0001");
        req.extend(pkt("no-progress\n"));
        let mut edits = Vec::new();
        for i in 0..n {
            let pub_ref = format!("refs/heads/pub/b-{i:04}");
            let priv_ref = format!("refs/heads/priv/h-{i:04}");
            edits.push(RefEdit {
                name: pub_ref.as_bytes().to_vec(),
                action: RefAction::Set(tip),
                expected: RefExpectation::Any,
            });
            edits.push(RefEdit {
                name: priv_ref.as_bytes().to_vec(),
                action: RefAction::Set(tip),
                expected: RefExpectation::Any,
            });
            req.extend(pkt(&format!("want-ref {pub_ref}\n")));
        }
        let log = RefLog {
            committer: Signature {
                name: b"Test".to_vec(),
                email: b"test@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            },
            message: b"scale ref setup".to_vec(),
        };
        repo_w.edit_refs(&edits, &log, || Ok(true))?;
        req.extend(pkt("done\n"));
        req.extend(b"0000");
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))?
            .write_all(
                b"\n[uploadpack]\n\tallowRefInWant = true\n\thideRefs = refs/heads/priv\n",
            )?;
        let srv = server::open(dir.path())?;
        let mut resp = Vec::new();
        server::upload_pack(
            &srv,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut req.as_slice(),
            &mut resp,
        )?;
        let pack_pos = resp
            .windows(9)
            .position(|w| w == b"packfile\n")
            .ok_or("missing packfile section")?;
        let header_packets = decode_pkt_lines(&resp[..pack_pos - 4])?;
        // 1 header ("wanted-refs\n") + n wanted ref lines + 1 delimiter ("0001").
        assert_eq!(header_packets.len(), n + 2);
        Ok(header_packets.len())
    };
    let s1 = measure(16)?;
    let s2 = measure(32)?;
    let s4 = measure(64)?;
    assert_eq!(s2 - s1, 16);
    assert_eq!(s4 - s2, 32);
    Ok(())
}
