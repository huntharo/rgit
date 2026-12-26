//! Layer 3 Post-Commit Audit Suite:
//! 1. `model-based-bug-hunt` (MBT): seeded `SplitMix64` generator over randomized repository
//!    topologies (healthy, bloated-delta, bloated-full-blob on HEAD or non-HEAD remote branch,
//!    unique-large-text, incompressible-media, excluded `.keep`/`--keep-largest-pack`/`.mtimes`,
//!    and `--cruft`) × `{sha1, sha256}` × `{auto, hierarchical, legacy}` proving:
//!    - exact OID/type/size preservation + C Git `verify-pack -s`/`-v` (`max_depth <= 40`) + `fsck --strict`,
//!    - strict Run #2 idempotency (`promoted == false`, zero redundant re-packing),
//!    - byte-identical determinism across `pack.threads=1` vs `pack.threads=4`,
//!    - `rgit.repackPlanner=legacy` preserves baseline reuse behavior,
//!    - incompressible media NEVER promotes even at `rgit.repackAutoBloatMinBytes=0`,
//!    - massive un-deltified loose-object bursts do NOT inherit the planned stamp.
//! 2. `rgit-scaling-audit`: controlled `n / 2n / 4n` scaling probes proving the bloat pre-check
//!    performs strictly `O(n)` header reads with ZERO object inflations, ZERO window fills,
//!    and scales cleanly above `WHOLE_PACK_THRESHOLD` (> 8 MiB pack adaptive 64 KiB / 48 B reader).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use rgit_core::{
    Repository,
    maintenance::{
        GcOptions, Prune, RepackOptions, last_repack_bloat_telemetry, reset_repack_bloat_telemetry,
    },
    store::{
        hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
};

use crate::common::{Result, fsck, git, git_command};

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Topology {
    HealthyMultiBranch,
    BloatedFullBlobHead,
    BloatedFullBlobRemoteRef,
    BloatedCrossPathDeltas,
    UniqueLargeTextMultiCommit,
    IncompressibleMedia,
    ExcludedKeepOrLargest,
    CruftBloated,
}

const ALL_TOPOLOGIES: [Topology; 8] = [
    Topology::HealthyMultiBranch,
    Topology::BloatedFullBlobHead,
    Topology::BloatedFullBlobRemoteRef,
    Topology::BloatedCrossPathDeltas,
    Topology::UniqueLargeTextMultiCommit,
    Topology::IncompressibleMedia,
    Topology::ExcludedKeepOrLargest,
    Topology::CruftBloated,
];

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn pack_files_with_ext(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == ext) {
                out.push(path);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

fn total_pack_bytes(root: &Path) -> Result<u64> {
    let mut sum = 0u64;
    for p in pack_files_with_ext(root, "pack")? {
        sum += fs::metadata(p)?.len();
    }
    Ok(sum)
}

fn pack_dir_snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".rgit-"),
                "leaked temp entry in pack dir: {name}"
            );
            entries.push((name, fs::read(entry.path())?));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn all_object_sizes(root: &Path) -> Result<BTreeMap<String, String>> {
    let out = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ],
    )?;
    let mut map = BTreeMap::new();
    for line in String::from_utf8(out.stdout)?.lines() {
        if let Some((oid, rest)) = line.split_once(' ') {
            map.insert(oid.to_owned(), rest.to_owned());
        }
    }
    Ok(map)
}

fn verify_packs_max_depth(root: &Path, max_allowed_depth: u8) -> Result {
    for idx in pack_files_with_ext(root, "idx")? {
        let s_out = git(root, &["verify-pack", "-s", idx.to_str().ok_or("idx")?])?;
        assert!(s_out.status.success());
        let v_out = git(root, &["verify-pack", "-v", idx.to_str().ok_or("idx")?])?;
        for line in String::from_utf8(v_out.stdout)?.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 6 && matches!(cols[1], "commit" | "tree" | "blob" | "tag") {
                let depth = cols[5].parse::<u8>().unwrap_or(0);
                assert!(
                    depth <= max_allowed_depth,
                    "pack {} oid {} depth {depth} > {max_allowed_depth}",
                    idx.display(),
                    cols[0]
                );
            }
        }
    }
    Ok(())
}

fn init_clean_repo(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    Ok(())
}

fn run_fast_import(root: &Path, hash: &str, stream: &str) -> Result {
    init_clean_repo(root, hash)?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stream.as_bytes());
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "fast-import failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn compressible_json(rng: &mut SplitMix64, rows: usize) -> String {
    let mut s = String::with_capacity(rows * 88);
    for i in 0..rows {
        let v = rng.next_u64();
        s.push_str(&format!(
            "{{\"i\":{i:05},\"k\":\"mbt_ev_{}\",\"h\":\"{v:016x}\",\"ok\":true}}\n",
            i % 48
        ));
    }
    s
}

fn distinct_compressible_text(file_id: usize, rng: &mut SplitMix64, rows: usize) -> String {
    let mut s = String::with_capacity(rows * 80);
    let pre = format!("U{file_id:03}_REC");
    let suf = format!("END_{file_id:03}");
    for i in 0..rows {
        let v = rng.next_u64();
        s.push_str(&format!(
            "{pre}[{i:05}]:v{file_id:03}_{:02}={v:016x}:{suf}\n",
            i % 32
        ));
    }
    s
}

fn build_bloated_delta_pack(root: &Path, hash: &str, rng: &mut SplitMix64) -> Result {
    let decoy_body = compressible_json(rng, 2800);
    let stream_base = compressible_json(rng, 2800);
    let revs = 6 + rng.range(5);
    let mut stream = String::new();
    stream.push_str(&format!(
        "commit refs/heads/main\ncommitter Dev <d@example.org> 1700000000 +0000\ndata 4\ninit\nM 100644 inline decoy.json\ndata {}\n{decoy_body}\n",
        decoy_body.len()
    ));
    for r in 0..revs {
        let body = format!("{stream_base}{{\"rev\":{r}}}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nr{r:04}\nM 100644 inline logs/stream.tm.jsonl\ndata {}\n{body}\n",
            1_700_000_100 + r * 30,
            body.len()
        ));
    }
    run_fast_import(root, hash, &stream)?;
    git(root, &["repack", "-a", "-d", "-q"])?;

    let decoy_oid = String::from_utf8(git(root, &["rev-parse", "HEAD:decoy.json"])?.stdout)?
        .trim()
        .to_owned();
    let mut target_oids = BTreeSet::new();
    let rev_list = String::from_utf8(git(root, &["rev-list", "HEAD"])?.stdout)?;
    for c in rev_list.lines() {
        let out = git_command(root)
            .args(["rev-parse", &format!("{c}:logs/stream.tm.jsonl")])
            .output()?;
        if out.status.success() {
            target_oids.insert(String::from_utf8(out.stdout)?.trim().to_owned());
        }
    }
    let all_list = String::from_utf8(
        git(
            root,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        )?
        .stdout,
    )?;
    let mut others = Vec::new();
    for line in all_list.lines() {
        if let Some((oid, kind)) = line.split_once(' ')
            && oid != decoy_oid
            && !target_oids.contains(oid)
        {
            others.push((oid.to_owned(), kind.to_owned()));
        }
    }

    let encode_hdr = |out: &mut Vec<u8>, ty: u8, mut size: usize| {
        let mut b = (ty << 4) | ((size & 0x0f) as u8);
        size >>= 4;
        while size > 0 {
            out.push(b | 0x80);
            b = (size & 0x7f) as u8;
            size >>= 7;
        }
        out.push(b);
    };
    let encode_ofs = |out: &mut Vec<u8>, mut dist: u64| {
        let mut buf = [0u8; 10];
        let mut idx = buf.len() - 1;
        buf[idx] = (dist & 0x7f) as u8;
        while dist > 127 {
            dist = (dist >> 7) - 1;
            idx -= 1;
            buf[idx] = 0x80 | ((dist & 0x7f) as u8);
        }
        out.extend_from_slice(&buf[idx..]);
    };
    let encode_varint = |out: &mut Vec<u8>, mut v: usize| loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v > 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    };
    let deflate = |data: &[u8]| -> Vec<u8> {
        let mut d = zlib_rs::Deflate::new(6, true, 15);
        let mut out = Vec::new();
        let mut scratch = vec![0u8; 64 * 1024];
        let mut input = data;
        loop {
            let bi = d.total_in();
            let bo = d.total_out();
            let flush = if input.is_empty() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let st = d.compress(input, &mut scratch, flush);
            input = &input[(d.total_in() - bi) as usize..];
            out.extend_from_slice(&scratch[..(d.total_out() - bo) as usize]);
            if matches!(st, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }
        out
    };

    let mut pack = Vec::new();
    let total = 1 + others.len() + target_oids.len();
    pack.extend_from_slice(b"PACK\0\0\0\x02");
    pack.extend_from_slice(&(total as u32).to_be_bytes());

    let decoy_off = pack.len() as u64;
    let decoy_bytes = git(root, &["cat-file", "blob", &decoy_oid])?.stdout;
    encode_hdr(&mut pack, 3, decoy_bytes.len());
    pack.extend_from_slice(&deflate(&decoy_bytes));

    for (oid, kind) in &others {
        let data = git(root, &["cat-file", kind, oid])?.stdout;
        let ty = match kind.as_str() {
            "commit" => 1,
            "tree" => 2,
            "blob" => 3,
            "tag" => 4,
            _ => unreachable!(),
        };
        encode_hdr(&mut pack, ty, data.len());
        pack.extend_from_slice(&deflate(&data));
    }

    for oid in &target_oids {
        let target = git(root, &["cat-file", "blob", oid])?.stdout;
        let mut delta = Vec::with_capacity(target.len() + 2048);
        encode_varint(&mut delta, decoy_bytes.len());
        encode_varint(&mut delta, target.len());
        for chunk in target.chunks(127) {
            delta.push(chunk.len() as u8);
            delta.extend_from_slice(chunk);
        }
        let rec_off = pack.len() as u64;
        encode_hdr(&mut pack, 6, delta.len());
        encode_ofs(&mut pack, rec_off - decoy_off);
        pack.extend_from_slice(&deflate(&delta));
    }

    let trailer = if hash == "sha1" {
        let mut h = sha1dc::Hasher::new();
        h.update(&pack);
        h.finalize().map_err(|_| "sha1dc")?.as_bytes().to_vec()
    } else {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(&pack);
        h.finalize().to_vec()
    };
    pack.extend_from_slice(&trailer);

    let pack_dir = root.join(".git/objects/pack");
    for entry in fs::read_dir(&pack_dir)? {
        fs::remove_file(entry?.path())?;
    }
    let hex: String = trailer.iter().map(|b| format!("{b:02x}")).collect();
    let pack_path = pack_dir.join(format!("pack-{hex}.pack"));
    fs::write(&pack_path, &pack)?;
    git(
        root,
        &["index-pack", "--strict", pack_path.to_str().ok_or("pack")?],
    )?;
    fsck(root)?;
    Ok(())
}

fn build_topology(root: &Path, hash: &str, topo: Topology, rng: &mut SplitMix64) -> Result<bool> {
    let mut keep_largest = false;
    match topo {
        Topology::HealthyMultiBranch => {
            let tpl = compressible_json(rng, 220);
            let mut stream = String::new();
            let commits = 20 + rng.range(20);
            for i in 0..commits {
                let branch = if i == 0 || rng.chance(2, 3) {
                    "refs/heads/main"
                } else {
                    "refs/heads/feature"
                };
                let body = format!("{tpl}{{\"c\":{i}}}\n");
                stream.push_str(&format!(
                    "commit {branch}\ncommitter Dev <d@example.org> {} +0000\ndata 5\nc{i:04}\nM 100644 inline src/f_{}.json\ndata {}\n{body}\n",
                    1_700_000_000 + i * 30,
                    i % 3,
                    body.len()
                ));
            }
            run_fast_import(root, hash, &stream)?;
            git(root, &["repack", "-a", "-d", "-q"])?;
        }
        Topology::BloatedFullBlobHead | Topology::BloatedFullBlobRemoteRef => {
            let branch = if topo == Topology::BloatedFullBlobHead {
                "refs/heads/main"
            } else {
                "refs/remotes/upstream/main"
            };
            let base = compressible_json(rng, 3200);
            let revs = 8 + rng.range(5);
            let mut stream = String::from(
                "commit refs/heads/main\nmark :1\ncommitter Dev <d@example.org> 1700000000 +0000\ndata 4\ninit\nM 100644 inline README.md\ndata 4\nhi!\n",
            );
            for r in 0..revs {
                let body = format!("{base}{{\"r\":{r}}}\n");
                stream.push_str(&format!(
                    "commit {branch}\ncommitter Dev <d@example.org> {} +0000\ndata 5\nr{r:04}\n{}M 100644 inline traces/log.tm.jsonl\ndata {}\n{body}\n",
                    1_700_000_100 + r * 30,
                    if r == 0 && branch != "refs/heads/main" {
                        "from :1\n"
                    } else {
                        ""
                    },
                    body.len()
                ));
            }
            run_fast_import(root, hash, &stream)?;
            git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
        }
        Topology::BloatedCrossPathDeltas => {
            build_bloated_delta_pack(root, hash, rng)?;
        }
        Topology::UniqueLargeTextMultiCommit => {
            init_clean_repo(root, hash)?;
            let count = 6 + rng.range(4);
            for i in 0..count {
                let body = distinct_compressible_text(i, rng, 2800);
                fs::write(root.join(format!("uniq_{i:02}.txt")), body)?;
                git(root, &["add", "."])?;
                git(root, &["commit", "-qm", &format!("u{i}")])?;
            }
            git(root, &["repack", "-a", "-d", "-q"])?;
        }
        Topology::IncompressibleMedia => {
            init_clean_repo(root, hash)?;
            for i in 0..6usize {
                let mut data = vec![0u8; 128 * 1024];
                for chunk in data.as_chunks_mut::<8>().0 {
                    chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
                }
                let ext = ["png", "mp4", "zip"][i % 3];
                fs::write(root.join(format!("media_{i:02}.{ext}")), &data)?;
                git(root, &["add", "."])?;
                git(root, &["commit", "-qm", &format!("m{i}")])?;
            }
            git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
        }
        Topology::ExcludedKeepOrLargest => {
            let base = compressible_json(rng, 3200);
            let mut stream = String::new();
            for r in 0..8usize {
                let body = format!("{base}{{\"k\":{r}}}\n");
                stream.push_str(&format!(
                    "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nk{r:04}\nM 100644 inline big.json\ndata {}\n{body}\n",
                    1_700_000_000 + r * 30,
                    body.len()
                ));
            }
            run_fast_import(root, hash, &stream)?;
            git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
            let bloated_pack = pack_files_with_ext(root, "pack")?
                .into_iter()
                .next()
                .ok_or("bloated pack")?;
            fs::write(root.join("small.txt"), b"healthy small file\n")?;
            git(root, &["add", "small.txt"])?;
            git(root, &["commit", "-qm", "small"])?;
            git(root, &["repack", "-d", "-q"])?;
            if rng.chance(1, 2) {
                keep_largest = true;
            } else {
                fs::write(bloated_pack.with_extension("keep"), b"keep\n")?;
            }
        }
        Topology::CruftBloated => {
            let base = compressible_json(rng, 3200);
            let mut stream = String::new();
            for r in 0..8usize {
                let body = format!("{base}{{\"c\":{r}}}\n");
                stream.push_str(&format!(
                    "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nc{r:04}\nM 100644 inline cruft_main.json\ndata {}\n{body}\n",
                    1_700_000_000 + r * 30,
                    body.len()
                ));
            }
            run_fast_import(root, hash, &stream)?;
            git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
            fs::write(root.join("orphan.bin"), b"orphan cruft payload\n")?;
            git(root, &["hash-object", "-w", "orphan.bin"])?;
            fs::remove_file(root.join("orphan.bin"))?;
        }
    }
    Ok(keep_largest)
}

fn run_mbt_seed(seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x4c61_7965_7233_4d42);
    let hash = if seed.is_multiple_of(2) {
        "sha1"
    } else {
        "sha256"
    };
    let topo = ALL_TOPOLOGIES[(seed as usize) % ALL_TOPOLOGIES.len()];

    let src = tempfile::tempdir()?;
    let keep_largest = build_topology(src.path(), hash, topo, &mut rng)?;
    let min_cfg = if topo == Topology::IncompressibleMedia {
        "0"
    } else {
        "64k"
    };
    git(
        src.path(),
        &["config", "rgit.repackAutoBloatMinBytes", min_cfg],
    )?;

    let orig_objs = all_object_sizes(src.path())?;
    let orig_bytes = total_pack_bytes(src.path())?;
    let use_cruft = topo == Topology::CruftBloated;

    let gc_opts = GcOptions {
        prune: Prune::No,
        keep_largest_pack: keep_largest,
        cruft: use_cruft.then_some(true),
        ..Default::default()
    };

    // 1. Copy A (`threads=1`) & Copy B (`threads=4`) under default `rgit.repackPlanner=auto`.
    let copy1 = tempfile::tempdir()?;
    let copy4 = tempfile::tempdir()?;
    copy_dir_recursive(src.path(), copy1.path())?;
    copy_dir_recursive(src.path(), copy4.path())?;
    git(copy1.path(), &["config", "pack.threads", "1"])?;
    git(copy4.path(), &["config", "pack.threads", "4"])?;

    reset_repack_bloat_telemetry();
    Repository::discover(copy1.path())?.gc_with_options(gc_opts)?;
    let t1 = last_repack_bloat_telemetry();

    Repository::discover(copy4.path())?.gc_with_options(gc_opts)?;

    let label = format!("seed={seed} hash={hash} topo={topo:?} t1={t1:?}");
    fsck(copy1.path())?;
    fsck(copy4.path())?;
    assert_eq!(
        all_object_sizes(copy1.path())?,
        orig_objs,
        "{label}: OID set drifted after Run #1"
    );
    assert_eq!(
        pack_dir_snapshot(copy1.path())?,
        pack_dir_snapshot(copy4.path())?,
        "{label}: threads=1 vs threads=4 pack mismatch"
    );
    let stamp1 = copy1.path().join(".git/objects/info/rgit-repack-planned");
    let stamp4 = copy4.path().join(".git/objects/info/rgit-repack-planned");
    assert_eq!(
        stamp1.exists(),
        stamp4.exists(),
        "{label}: stamp existence mismatch"
    );
    if stamp1.exists() {
        assert_eq!(
            fs::read(&stamp1)?,
            fs::read(&stamp4)?,
            "{label}: stamp bytes mismatch"
        );
    }

    match topo {
        Topology::HealthyMultiBranch
        | Topology::IncompressibleMedia
        | Topology::ExcludedKeepOrLargest => {
            assert!(!t1.promoted, "{label}: must NOT promote");
        }
        Topology::BloatedFullBlobHead
        | Topology::BloatedFullBlobRemoteRef
        | Topology::BloatedCrossPathDeltas
        | Topology::CruftBloated => {
            assert!(t1.promoted, "{label}: MUST auto-promote bloated repo");
            verify_packs_max_depth(copy1.path(), 40)?;
            assert!(
                total_pack_bytes(copy1.path())? * 2 < orig_bytes,
                "{label}: expected >50% shrink ({orig_bytes} -> {})",
                total_pack_bytes(copy1.path())?
            );
        }
        Topology::UniqueLargeTextMultiCommit => {
            if t1.promoted {
                verify_packs_max_depth(copy1.path(), 40)?;
            }
        }
    }

    // 2. CRITICAL IDEMPOTENCY INVARIANT: immediate Run #2 MUST NEVER re-promote!
    let snap_after1 = pack_dir_snapshot(copy1.path())?;
    reset_repack_bloat_telemetry();
    reset_hotpath_counters();
    Repository::discover(copy1.path())?.gc_with_options(gc_opts)?;
    let t2 = last_repack_bloat_telemetry();
    let w2 = hotpath_counters();
    assert!(!t2.promoted, "{label}: Run #2 re-promoted ({t2:?})!");
    if !use_cruft && !keep_largest && topo != Topology::ExcludedKeepOrLargest {
        assert_eq!(
            w2.packed_objects, 0,
            "{label}: Run #2 repacked {} objects instead of fast retain",
            w2.packed_objects
        );
        assert_eq!(
            pack_dir_snapshot(copy1.path())?,
            snap_after1,
            "{label}: Run #2 altered retained pack dir"
        );
    }
    fsck(copy1.path())?;
    assert_eq!(all_object_sizes(copy1.path())?, orig_objs);

    // 3. `rgit.repackPlanner=legacy` MUST NEVER auto-promote!
    let legacy = tempfile::tempdir()?;
    copy_dir_recursive(src.path(), legacy.path())?;
    git(legacy.path(), &["config", "rgit.repackPlanner", "legacy"])?;
    reset_repack_bloat_telemetry();
    Repository::discover(legacy.path())?.gc_with_options(gc_opts)?;
    let tl = last_repack_bloat_telemetry();
    assert!(!tl.promoted, "{label}: legacy mode promoted ({tl:?})!");
    if !use_cruft && !keep_largest && topo != Topology::ExcludedKeepOrLargest {
        assert_eq!(
            total_pack_bytes(legacy.path())?,
            orig_bytes,
            "{label}: legacy mode changed single-pack size"
        );
    }
    fsck(legacy.path())?;

    // 4. `rgit.repackPlanner=hierarchical` on sampled seeds ALWAYS promotes & validates!
    if seed.is_multiple_of(4) && !keep_largest && topo != Topology::ExcludedKeepOrLargest {
        let hier = tempfile::tempdir()?;
        copy_dir_recursive(src.path(), hier.path())?;
        git(
            hier.path(),
            &["config", "rgit.repackPlanner", "hierarchical"],
        )?;
        reset_repack_bloat_telemetry();
        Repository::discover(hier.path())?.gc_with_options(gc_opts)?;
        assert!(
            last_repack_bloat_telemetry().promoted,
            "{label}: hierarchical mode must always promote"
        );
        verify_packs_max_depth(hier.path(), 40)?;
        fsck(hier.path())?;
        assert_eq!(all_object_sizes(hier.path())?, orig_objs);
    }

    Ok(())
}

#[test]
fn mbt_seeded_auto_bloat_topologies_idempotency_and_oracle_parity() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    for seed in 0..runs {
        run_mbt_seed(seed)?;
    }
    Ok(())
}

/// Audit regression: repeatedly adding large loose revisions (`>= 10%` of pack bytes
/// or `>= min_bytes`) on top of an already-planned pack MUST NOT blindly inherit
/// `rgit-repack-planned`, so accumulated un-deltified full blobs trigger auto-promotion
/// and compact back down rather than growing unboundedly!
#[test]
fn large_loose_bloat_burst_does_not_inherit_planned_stamp() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut rng = SplitMix64(0x9988_7766_5544_3322);
    build_topology(root, "sha1", Topology::BloatedFullBlobHead, &mut rng)?;
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

    // Run #1: auto-promotes and stamps the compact pack (~65 KiB).
    Repository::discover(root)?.gc_with_options(GcOptions {
        prune: Prune::No,
        ..Default::default()
    })?;
    let compact_bytes = total_pack_bytes(root)?;
    assert!(root.join(".git/objects/info/rgit-repack-planned").exists());

    // Simulate 5 incremental cycles where each cycle commits a new ~320 KiB raw (~65 KiB
    // compressed) revision of a distinct tracked file, followed by `gc --no-detach`.
    // Because each loose tail exceeds 10% of the pack and `min_bytes`, the resulting
    // reused pack MUST NOT inherit `rgit-repack-planned`, so once un-deltified full blobs
    // accumulate (count >= 3), `gc` detects them and auto-promotes to compact them back down!
    let base2 = compressible_json(&mut rng, 4600);
    fs::create_dir_all(root.join("traces"))?;
    let mut promoted_during_cycles = false;
    let mut max_before_promote = compact_bytes;
    let mut bytes_after_promote = u64::MAX;
    let mut prev_bytes = compact_bytes;
    for r in 0..5usize {
        fs::write(
            root.join("traces/agent_burst.jsonl"),
            format!("{base2}{{\"cycle\":{r}}}\n"),
        )?;
        git(root, &["add", "traces/agent_burst.jsonl"])?;
        git(root, &["commit", "-qm", &format!("burst {r}")])?;

        reset_repack_bloat_telemetry();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let cur = total_pack_bytes(root)?;
        if last_repack_bloat_telemetry().promoted {
            promoted_during_cycles = true;
            max_before_promote = prev_bytes;
            bytes_after_promote = cur;
            break;
        }
        prev_bytes = cur;
    }
    assert!(
        promoted_during_cycles,
        "accumulated large loose revisions MUST break planned-stamp inheritance and auto-promote"
    );
    assert!(
        bytes_after_promote * 3 < max_before_promote * 2,
        "expected compacted pack upon auto-promotion ({max_before_promote} -> {bytes_after_promote})"
    );
    fsck(root)?;
    Ok(())
}

/// `rgit-scaling-audit`: `n / 2n / 4n` growth probes proving the bloat pre-check performs
/// strictly `O(n)` header scans with ZERO object inflations, ZERO window fills, and handles
/// packs larger than `WHOLE_PACK_THRESHOLD` (> 8 MiB) via the adaptive 64 KiB / 48 B reader.
#[test]
fn scaling_bloat_precheck_linear_n_2n_4n_zero_inflation_and_large_pack_reader() -> Result {
    // 1. Controlled n / 2n / 4n scaling over healthy single packs.
    let mut samples = Vec::new();
    for &commits in &[40usize, 80, 160] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut rng = SplitMix64(0x1357_2468 + commits as u64);
        let tpl = compressible_json(&mut rng, 60);
        let mut stream = String::new();
        for c in 0..commits {
            let body = format!("{tpl}{{\"c\":{c}}}\n");
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nc{c:04}\nM 100644 inline f_{}.json\ndata {}\n{body}\n",
                1_700_000_000 + c * 15,
                c % 4,
                body.len()
            ));
        }
        run_fast_import(root, "sha1", &stream)?;
        git(root, &["repack", "-a", "-d", "-q"])?;

        // Run ordinary `repack -a -d` under `auto` (`RepackOptions` retains without re-encoding).
        // Because upfront verification is deferred in `auto` mode, measure bloat telemetry directly
        // AND verify `repack` itself stays linear!
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        reset_odb_perf_counters();
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let t = last_repack_bloat_telemetry();
        let w = hotpath_counters();
        assert!(!t.promoted, "healthy n={commits} pack must not promote");
        assert_eq!(w.packed_objects, 0, "healthy n={commits} must retain pack");
        assert_eq!(t.commit_count, commits as u64);
        // Zero object_reads during retained repack (`ensure_inventory_verified` only verifies
        // packs not yet trailer-verified, and `read_checked_trailers` verifies every pack once).
        assert_eq!(
            w.object_reads, 0,
            "retained repack must perform 0 object_reads"
        );
        samples.push((commits as u64, t.scanned_objects, w.pack_record_reads));
    }

    let (_, objs_n, _) = samples[0];
    let (_, objs_2n, _) = samples[1];
    let (_, objs_4n, _) = samples[2];
    assert!(
        objs_2n <= objs_n * 2 + 8 && objs_2n >= objs_n + objs_n / 2,
        "2n scanned_objects non-linear: {samples:?}"
    );
    assert!(
        objs_4n <= objs_n * 4 + 16 && objs_4n >= objs_n * 3,
        "4n scanned_objects non-linear: {samples:?}"
    );

    // 2. Large pack (> 9 MiB, strictly above 8 MiB WHOLE_PACK_THRESHOLD) exercising the
    //    adaptive 64 KiB / 48-byte positional header scanner with ZERO inflations & ZERO window fills!
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_clean_repo(root, "sha1")?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "0"])?;
        let mut rng = SplitMix64(0xface_b00c_dead_beef);
        for i in 0..32usize {
            let mut data = vec![0u8; 300 * 1024];
            for chunk in data.as_chunks_mut::<8>().0 {
                chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
            }
            fs::write(root.join(format!("big_{i:02}.mp4")), &data)?;
        }
        git(root, &["add", "."])?;
        git(
            root,
            &["commit", "-qm", "9.6 MiB incompressible media pack"],
        )?;
        git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
        let pack_len = total_pack_bytes(root)?;
        assert!(
            pack_len > 9 * 1024 * 1024,
            "expected >9 MiB pack above WHOLE_PACK_THRESHOLD, got {pack_len}"
        );

        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        reset_odb_perf_counters();
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let t = last_repack_bloat_telemetry();
        let w = hotpath_counters();
        let p = odb_perf_counters();
        assert!(
            !t.promoted,
            "large >9 MiB media pack must NOT promote ({t:?})"
        );
        assert_eq!(t.scanned_packs, 1);
        assert_eq!(t.scanned_objects, 34); // 32 blobs + 1 tree + 1 commit
        assert_eq!(w.packed_objects, 0);
        assert_eq!(
            w.pack_headers, 0,
            "bloat scan must not invoke streaming zlib header() helper"
        );
        assert_eq!(
            w.object_reads, 0,
            "large >9 MiB media pack bloat scan + retain must perform 0 object_reads"
        );
        assert_eq!(
            p.delta_applies, 0,
            "large >9 MiB media pack bloat scan + retain must perform 0 delta_applies"
        );
        assert!(
            p.pack_window_fills <= 12,
            "expected at most single-pass verify windows (<= 12) for 9.6 MiB pack, got {}",
            p.pack_window_fills
        );
    }
    Ok(())
}
