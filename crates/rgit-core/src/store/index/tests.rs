//! The slab reader accepts exactly what the owned reader accepts, and yields
//! the same rows, for generated and mutated indexes of every version.

use std::sync::OnceLock;
use std::time::SystemTime;

use rgit_kernel::index;
use rgit_kernel::oid::HashKind;
use rgit_kernel::resolve_undo;

use super::{ComponentCache, Decoded, IndexView, Loaded, PARALLEL_CHECKSUM};
use crate::Error;
use crate::inspection::{
    decode_index, encode_native_index_with_sparse, hash_bytes, resolve_undo_extension,
    validate_path,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Path position, stage, seed, stat words, assume-valid, skip-worktree and
/// intent-to-add.
type Row = (usize, u8, u32, [u32; 10], bool, bool, bool);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next().is_multiple_of(one_in)
    }
}

/// Names that form prefix, sibling, case and file/directory overlaps, plus
/// bytes the portable rules reject but native Unix paths accept. Only the
/// names native to this platform are generated (see `native_names`).
const NAMES: &[&[u8]] = &[
    b"a",
    b"a-b",
    b"a.d",
    b"ab",
    b"B",
    b"b",
    b"c",
    b"dir",
    b"z",
    b"x y",
    b"back\\slash",
    b"colon:",
    b"\xc3\xa9t\xc3\xa9",
];

/// The `NAMES` this platform accepts as path components. Windows refuses
/// backslash and colon, so generated indexes there stay mostly valid; the
/// byte mutations still exercise refusal on every platform.
fn native_names() -> Vec<&'static [u8]> {
    NAMES
        .iter()
        .copied()
        .filter(|name| crate::inspection::native_component_ok(name))
        .collect()
}

fn path(rng: &mut Rng) -> Vec<u8> {
    let names = native_names();
    let depth = 1 + rng.below(4);
    let mut path = Vec::new();
    for level in 0..depth {
        if level != 0 {
            path.push(b'/');
        }
        path.extend_from_slice(names[rng.below(names.len())]);
    }
    // Mostly distinct leaf names; the rest form file/directory conflicts.
    if !rng.chance(12) {
        path.extend_from_slice(b".f");
    }
    if rng.chance(40) {
        // Long enough to need the 0xfff name-length escape.
        path.push(b'/');
        path.extend(std::iter::repeat_n(b'L', 4100));
    }
    path
}

struct Generated {
    paths: Vec<Vec<u8>>,
    rows: Vec<Row>,
}

/// Sorted rows with conflicts, flags and arbitrary stat data. The rows may
/// still hold file/directory conflicts, which both readers must refuse.
fn generate(rng: &mut Rng, version: u8) -> Generated {
    let mut paths: Vec<Vec<u8>> = (0..1 + rng.below(40)).map(|_| path(rng)).collect();
    paths.sort();
    paths.dedup();
    let mut rows = Vec::new();
    for position in 0..paths.len() {
        let stages: Vec<u8> = if rng.chance(6) {
            let mut stages: Vec<u8> = (1..=3).filter(|_| rng.chance(2)).collect();
            if stages.is_empty() {
                stages.push(2);
            }
            stages
        } else {
            vec![0]
        };
        for stage in stages {
            let mode = [0o100644, 0o100755, 0o120000, 0o160000][rng.below(4)];
            let mut stat = [0u32; 10];
            for word in &mut stat {
                *word = rng.next() as u32;
            }
            stat[6] = mode;
            let extended = version >= 3 && rng.chance(4);
            rows.push((
                position,
                stage,
                mode,
                stat,
                rng.chance(5),
                extended && rng.chance(2),
                extended && stage == 0 && rng.chance(2),
            ));
        }
    }
    Generated { paths, rows }
}

fn encode(
    generated: &Generated,
    version: u8,
    hash: HashKind,
    extra: &[u8],
    rng: &mut Rng,
) -> Result<Vec<u8>, Error> {
    let ids: Vec<_> = generated
        .rows
        .iter()
        .map(|row| hash_bytes(hash, &row.0.to_be_bytes()).map(|id| id.oid()))
        .collect::<Result<_, _>>()?;
    let entries: Vec<index::Entry<'_>> = generated
        .rows
        .iter()
        .zip(&ids)
        .map(
            |(&(position, stage, _, stat, assume_valid, skip_worktree, intent_to_add), &oid)| {
                index::Entry {
                    stat,
                    oid,
                    path: &generated.paths[position],
                    stage,
                    assume_valid,
                    skip_worktree,
                    intent_to_add,
                }
            },
        )
        .collect();
    let mut data = encode_native_index_with_sparse(&entries, version, hash, false, extra)?;
    if rng.chance(3) {
        data.resize(data.len() + hash.byte_len(), 0);
    } else {
        let checksum = hash_bytes(hash, &data)?;
        data.extend_from_slice(checksum.as_slice());
    }
    Ok(data)
}

fn extension(signature: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = signature.to_vec();
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// Framed extensions and the `TREE` and `UNTR` payloads among them.
type Extensions = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

fn extensions(rng: &mut Rng, hash: HashKind, paths: &[Vec<u8>]) -> Result<Extensions, Error> {
    let mut extra = Vec::new();
    let mut tree = None;
    let mut untracked = None;
    if rng.chance(2) {
        let id = hash_bytes(hash, b"tree")?;
        let mut payload = b"\x001 0\n".to_vec();
        payload.extend_from_slice(id.as_slice());
        extra.extend(extension(b"TREE", &payload));
        tree = Some(payload);
    }
    if rng.chance(2)
        && let Some(path) = paths.first()
    {
        let id = hash_bytes(hash, b"resolved")?.oid();
        extra.extend(resolve_undo_extension(
            &[resolve_undo::Record {
                path: path.clone(),
                stages: [Some((0o100644, id)), None, Some((0o100755, id))],
            }],
            hash,
        )?);
    }
    if rng.chance(3) {
        extra.extend(extension(b"UNTR", b"opaque untracked cache"));
        untracked = Some(b"opaque untracked cache".to_vec());
    }
    if rng.chance(3) {
        let mut monitor = vec![0, 0, 0, 2];
        monitor.extend_from_slice(b"token\0");
        monitor.extend_from_slice(&[0; 12]);
        extra.extend(extension(b"FSMN", &monitor));
    }
    if rng.chance(8) {
        // A repeated cache signature is ambiguous: neither copy is used.
        // A lone copy is simply the extension.
        extra.extend(extension(b"TREE", b"\x00-1 0\n"));
        tree = match tree {
            Some(_) => None,
            None => Some(b"\x00-1 0\n".to_vec()),
        };
    }
    Ok((extra, tree, untracked))
}

/// Rows and monitor-token presence from either reader, or an error.
type Outcome = Result<(Vec<String>, bool), String>;

fn owned(data: &[u8], hash: HashKind) -> Outcome {
    let state =
        decode_index(data, hash, SystemTime::UNIX_EPOCH, None).map_err(|e| format!("{e:?}"))?;
    let rows = state
        .entries
        .iter()
        .map(|entry| format!("{:?}", entry.kernel_entry()))
        .collect();
    Ok((rows, state.fsmonitor.is_some()))
}

fn slab(data: &[u8], hash: HashKind) -> Outcome {
    match IndexView::read(data.to_vec(), hash, SystemTime::UNIX_EPOCH)
        .map_err(|e| format!("{e:?}"))?
    {
        Decoded::View(view) => {
            let rows = view
                .iter()
                .map(|entry| format!("{:?}", entry.to_stored().kernel_entry()))
                .collect();
            Ok((rows, view.fsmonitor().is_some()))
        }
        // Sparse rows are validated and expanded by the owned reader.
        Decoded::Sparse(bytes) => owned(&bytes, hash),
    }
}

fn agree(data: &[u8], hash: HashKind, label: &str) -> bool {
    let (expected, actual) = (owned(data, hash), slab(data, hash));
    match (&expected, &actual) {
        (Ok(a), Ok(b)) => assert_eq!(a, b, "{label}: rows differ"),
        (Err(_), Err(_)) => {}
        _ => panic!("{label}: owned {expected:?} but slab {actual:?}"),
    }
    expected.is_ok()
}

/// Generated indexes of every version and hash, with optional extensions,
/// decode to identical rows, extension payloads and monitor tokens.
#[test]
fn slab_rows_match_owned_reader_for_generated_indexes() -> TestResult {
    let mut rng = Rng(0x5eed_1dec_0de0_0001);
    let mut accepted = 0;
    for round in 0..600 {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for version in [2u8, 3, 4] {
                let generated = generate(&mut rng, version);
                let (extra, tree, untracked) = extensions(&mut rng, hash, &generated.paths)?;
                let Ok(data) = encode(&generated, version, hash, &extra, &mut rng) else {
                    continue;
                };
                if agree(&data, hash, &format!("round {round} v{version} {hash:?}")) {
                    accepted += 1;
                    if let Decoded::View(view) =
                        IndexView::read(data, hash, SystemTime::UNIX_EPOCH)?
                    {
                        assert_eq!(view.extension(b"TREE").map(<[u8]>::to_vec), tree);
                        assert_eq!(view.extension(b"UNTR").map(<[u8]>::to_vec), untracked);
                    }
                }
            }
        }
    }
    // Most generated indexes are valid; conflicts make the rest invalid.
    assert!(accepted > 1000, "only {accepted} indexes were accepted");
    Ok(())
}

/// Random byte flips, insertions, deletions and truncations (with the
/// checksum recomputed, so the structure is what is tested) are accepted
/// or refused by both readers alike.
#[test]
fn slab_and_owned_readers_agree_on_mutated_indexes() -> TestResult {
    let mut rng = Rng(0xbad5_eed5_0000_0002);
    let mut refused = 0;
    let mut accepted = 0;
    for round in 0..400 {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for version in [2u8, 3, 4] {
                let generated = generate(&mut rng, version);
                let (extra, _, _) = extensions(&mut rng, hash, &generated.paths)?;
                let Ok(valid) = encode(&generated, version, hash, &extra, &mut rng) else {
                    continue;
                };
                let width = hash.byte_len();
                for mutation in 0..8 {
                    let mut body = valid[..valid.len() - width].to_vec();
                    match rng.below(4) {
                        0 => {
                            let at = rng.below(body.len());
                            body[at] ^= 1 << rng.below(8);
                        }
                        1 => {
                            let at = rng.below(body.len());
                            body[at] = [0, b'/', b'.', 0xff, b'A'][rng.below(5)];
                        }
                        2 => {
                            let at = rng.below(body.len());
                            body.remove(at);
                        }
                        _ => body.truncate(rng.below(body.len())),
                    }
                    let checksum = hash_bytes(hash, &body)?;
                    body.extend_from_slice(checksum.as_slice());
                    let label = format!("round {round} v{version} {hash:?} mutation {mutation}");
                    if agree(&body, hash, &label) {
                        accepted += 1;
                    } else {
                        refused += 1;
                    }
                }
            }
        }
    }
    assert!(
        refused > 1000 && accepted > 100,
        "{refused} refused, {accepted} accepted"
    );
    Ok(())
}

/// Every truncation of a valid index, and a corrupted checksum, is refused
/// by both readers without panicking.
#[test]
fn truncation_and_checksum_damage_are_refused() -> TestResult {
    let mut rng = Rng(0x7a11_0000_0000_0003);
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        for version in [2u8, 3, 4] {
            let mut data = loop {
                let generated = generate(&mut rng, version);
                let (extra, _, _) = extensions(&mut rng, hash, &generated.paths)?;
                let data = encode(&generated, version, hash, &extra, &mut Rng(9))?;
                if agree(&data, hash, "candidate") {
                    break data;
                }
            };
            for end in 0..data.len() {
                assert!(!agree(&data[..end], hash, &format!("truncated to {end}")));
            }
            let last = data.len() - 1;
            data[last] ^= 1;
            assert!(slab(&data, hash).is_err(), "corrupt checksum accepted");
        }
    }
    Ok(())
}

/// The version 4 prefix and end-of-index framing, extended flags in a
/// version 2 file, split indexes and sparse markers.
#[test]
fn framing_edge_cases_match_owned_reader() -> TestResult {
    let hash = HashKind::Sha1;
    let oid = hash_bytes(hash, b"entry")?.oid();
    let mut stat = [0; 10];
    stat[6] = 0o100644;
    let entry = |path: &'static [u8]| index::Entry {
        stat,
        oid,
        path,
        stage: 0,
        assume_valid: false,
        skip_worktree: false,
        intent_to_add: false,
    };
    let entries = [entry(b"a/b"), entry(b"a/c"), entry(b"b")];
    let seal = |mut body: Vec<u8>| -> Result<Vec<u8>, Error> {
        let checksum = hash_bytes(hash, &body)?;
        body.extend_from_slice(checksum.as_slice());
        Ok(body)
    };
    // Prefixes can stay live past punctuation and nested prefixes.
    for (last, valid) in [
        (b"a/c".as_slice(), false),
        (b"a-/c", false),
        (b"a0/c", true),
    ] {
        let mut rows = [
            entry(b"a"),
            entry(b"a-"),
            entry(b"a-.b"),
            entry(b"a.d"),
            entry(last),
        ];
        rows.sort_by_key(|e| e.path);
        for version in [2, 3, 4] {
            let encoded = encode_native_index_with_sparse(&rows, version, hash, false, &[])?;
            assert_eq!(agree(&seal(encoded)?, hash, "stage-zero prefixes"), valid);
        }
    }
    // Version 4 writes IEOT and EOIE; both readers keep the rows.
    let v4 = seal(encode_native_index_with_sparse(
        &entries,
        4,
        hash,
        false,
        &[],
    )?)?;
    assert!(agree(&v4, hash, "v4 with IEOT/EOIE"));
    // A removal longer than the previous path.
    let mut bad_prefix = v4[..v4.len() - 20].to_vec();
    let second = 12 + (40 + 20 + 2 + 1 + b"a/b".len() + 1) + 40 + 20 + 2;
    bad_prefix[second] = 9;
    assert!(!agree(&seal(bad_prefix)?, hash, "v4 bad prefix"));
    // Extended flags are refused in version 2.
    let mut v2 = encode_native_index_with_sparse(&entries, 2, hash, false, &[])?;
    v2[12 + 40 + 20] |= 0x40;
    assert!(!agree(&seal(v2)?, hash, "v2 extended"));
    // A split index is handed to the owned reader. With a null base it needs
    // no shared file, so both readers yield the same rows.
    let link = seal(encode_native_index_with_sparse(
        &entries,
        2,
        hash,
        false,
        &extension(b"link", &[0; 20]),
    )?)?;
    assert!(matches!(
        IndexView::read(link.clone(), hash, SystemTime::UNIX_EPOCH),
        Ok(Decoded::Sparse(_))
    ));
    assert!(agree(&link, hash, "split index"));
    // A lowercase optional extension is refused, an uppercase one kept.
    for (signature, ok) in [(b"abcd", false), (b"ABCD", true)] {
        let data = seal(encode_native_index_with_sparse(
            &entries,
            3,
            hash,
            false,
            &extension(signature, b"x"),
        )?)?;
        assert_eq!(agree(&data, hash, "extension case"), ok);
    }
    // A sparse index defers to the owned reader's expansion.
    let mut sparse_entries = entries.to_vec();
    sparse_entries[2] = index::Entry {
        stat: {
            let mut stat = stat;
            stat[6] = 0o040000;
            stat
        },
        path: b"d/",
        skip_worktree: true,
        ..entries[0]
    };
    let sparse = seal(encode_native_index_with_sparse(
        &sparse_entries,
        3,
        hash,
        true,
        &[],
    )?)?;
    assert!(matches!(
        IndexView::read(sparse.clone(), hash, SystemTime::UNIX_EPOCH)?,
        Decoded::Sparse(_)
    ));
    assert!(agree(&sparse, hash, "sparse"));
    // Re-encoded expanded rows keep their paths whatever the stored version.
    for version in [2u8, 3, 4] {
        let data = seal(encode_native_index_with_sparse(
            &entries,
            version,
            hash,
            false,
            &[],
        )?)?;
        let mut state = decode_index(&data, hash, SystemTime::UNIX_EPOCH, None)?;
        state.version = version;
        let view = IndexView::from_state(state)?;
        let paths: Vec<&[u8]> = view.iter().map(|entry| entry.path).collect();
        assert_eq!(paths, [&b"a/b"[..], b"a/c", b"b"], "v{version}");
    }
    Ok(())
}

/// Accepting a path component by component, reusing the components of the
/// previous path's directory, agrees with whole-path validation.
#[test]
fn component_cache_matches_whole_path_validation() {
    let mut rng = Rng(0xc0de_0000_0000_0004);
    let parts: &[&[u8]] = &[
        b"a",
        b"ab",
        b"a.",
        b"",
        b".git",
        b"GIT~1",
        b"x y",
        b"dir",
        b"..",
        b"d\\e",
        b"c:",
        b"\xc3\xa9",
        b"\x00",
    ];
    for _ in 0..20_000 {
        let mut paths: Vec<Vec<u8>> = (0..1 + rng.below(6))
            .map(|_| {
                let mut path = Vec::new();
                for level in 0..1 + rng.below(4) {
                    if level != 0 {
                        path.push(b'/');
                    }
                    path.extend_from_slice(parts[rng.below(parts.len())]);
                }
                path
            })
            .collect();
        paths.sort();
        let mut cache = ComponentCache::default();
        for path in &paths {
            let expected = validate_path(path).is_ok();
            assert_eq!(
                cache.valid(path),
                expected,
                "{:?}",
                String::from_utf8_lossy(path)
            );
            if !expected {
                break;
            }
        }
    }
}

/// Lookups and ranges over the view.
#[test]
fn lookups_and_directory_ranges() -> TestResult {
    let hash = HashKind::Sha1;
    let oid = hash_bytes(hash, b"entry")?.oid();
    let mut stat = [0; 10];
    stat[6] = 0o100644;
    let paths: [&[u8]; 6] = [b"a-b", b"a/b", b"a/c/d", b"a0", b"b", b"b/c"];
    let mut entries: Vec<index::Entry<'_>> = paths
        .iter()
        .map(|path| index::Entry {
            stat,
            oid,
            path,
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
        })
        .collect();
    // `b` and `b/c` coexist only in different conflict stages.
    entries[4].stage = 1;
    entries[5].stage = 2;
    let mut data = encode_native_index_with_sparse(&entries, 2, hash, false, &[])?;
    data.resize(data.len() + 20, 0);
    let Decoded::View(view) = IndexView::read(data, hash, SystemTime::UNIX_EPOCH)? else {
        return Err("expected a view".into());
    };
    assert_eq!(view.len(), 6);
    assert_eq!(view.directory_range(b"a"), (1, 3));
    assert_eq!(view.directory_range(b""), (0, 6));
    assert_eq!(view.directory_range(b"b"), (5, 6));
    assert_eq!(view.directory_range(b"z"), (6, 6));
    assert_eq!(view.lower_bound(b"a0"), 3);
    assert!(view.stage_zero(b"a/b").is_some());
    assert!(view.stage_zero(b"b").is_none(), "stage 1 only");
    assert_eq!(view.stage(4), 1);
    assert_eq!(view.mode(0), 0o100644);
    assert!(view.heap_bytes() > 0);
    Ok(())
}

fn checksum_failure<A, F>(loaded: Result<Loaded<A, F>, Error>) -> bool {
    matches!(
        loaded,
        Err(Error::Kernel(
            rgit_kernel::KernelError::InvalidIndexChecksum
        ))
    )
}

/// Indexes above the threading threshold decode alongside checksum verification.
/// Damage is still reported as a checksum
/// failure before any structural error, and no analysis escapes it.
#[test]
fn threaded_reader_matches_owned_reader_and_reports_checksum_first() -> TestResult {
    let hash = HashKind::Sha1;
    let oid = hash_bytes(hash, b"entry")?.oid();
    let mut stat = [0; 10];
    stat[6] = 0o100644;
    let paths: Vec<Vec<u8>> = (0..60_000)
        .map(|n| format!("dir{:04}/file-{n:06}-with-a-longer-name", n / 100).into_bytes())
        .collect();
    let entries: Vec<index::Entry<'_>> = paths
        .iter()
        .map(|path| index::Entry {
            stat,
            oid,
            path,
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
        })
        .collect();
    for version in [2u8, 4] {
        let mut data = encode_native_index_with_sparse(&entries, version, hash, false, &[])?;
        let checksum = hash_bytes(hash, &data)?;
        data.extend_from_slice(checksum.as_slice());
        assert!(
            data.len() >= PARALLEL_CHECKSUM,
            "v{version} index too small to thread"
        );
        assert!(agree(&data, hash, "threaded"));

        let slot = OnceLock::new();
        let (loaded, overlapped) = IndexView::read_with(
            &slot,
            data.clone(),
            hash,
            SystemTime::UNIX_EPOCH,
            || 7,
            |view| view.len(),
        );
        assert!(matches!(loaded, Ok(Loaded::View(rows)) if rows == paths.len()));
        assert_eq!(overlapped, 7);
        assert_eq!(slot.get().map(IndexView::len), Some(paths.len()));

        // A damaged trailer must not publish a view or run analysis.
        let mut trailer = data.clone();
        let last = trailer.len() - 1;
        trailer[last] ^= 1;
        let slot = OnceLock::new();
        let (loaded, ()) = IndexView::read_with(
            &slot,
            trailer,
            hash,
            SystemTime::UNIX_EPOCH,
            || (),
            |_| panic!("analyzed a corrupt index"),
        );
        assert!(checksum_failure(loaded), "v{version} damaged trailer");
        assert!(slot.get().is_none());

        // A damaged header fails both checks; the checksum is reported.
        let mut header = data.clone();
        header[0] = b'X';
        let slot = OnceLock::new();
        let (loaded, ()) = IndexView::read_with(
            &slot,
            header,
            hash,
            SystemTime::UNIX_EPOCH,
            || (),
            |view| view.len(),
        );
        assert!(checksum_failure(loaded), "v{version} damaged header");
        assert!(slot.get().is_none());
    }
    Ok(())
}

#[test]
fn invalid_descendant_or_count_disqualifies_its_ancestors() -> TestResult {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let id = hash_bytes(hash, b"synthetic")?;
        let mut stat = [0; 10];
        stat[6] = 0o100644;
        let entries = [index::Entry {
            stat,
            oid: id.oid(),
            path: b"a/b/file",
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
        }];
        for count in [-1, 0, 1, 2] {
            let mut data = Vec::new();
            for (name, n, children) in [("", 1, 1), ("a", 1, 1), ("b", count, 0)] {
                data.extend_from_slice(format!("{name}\0{n} {children}\n").as_bytes());
                if n >= 0 {
                    data.extend_from_slice(id.as_bytes());
                }
            }
            let mut bytes = encode_native_index_with_sparse(
                &entries,
                2,
                hash,
                false,
                &extension(b"TREE", &data),
            )?;
            bytes.extend_from_slice(hash_bytes(hash, &bytes)?.as_bytes());
            let Decoded::View(view) = IndexView::read(bytes, hash, SystemTime::UNIX_EPOCH)? else {
                return Err("expected nonsparse view".into());
            };
            let mut parsed = super::cache_tree::Cache::read(&view, hash).ok_or("missing cache")?;
            parsed.bind(view.iter());
            assert_eq!(parsed.dirs.len(), 3);
            for node in &parsed.dirs {
                assert_eq!(node.cached.is_some(), count == 1, "{hash:?} {count}");
            }
        }
    }
    Ok(())
}
