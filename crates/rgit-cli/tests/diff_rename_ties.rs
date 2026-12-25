//! Sources that tie on similarity pair the way C Git's candidate slots decide.
//!
//! Every fixture is a pair of commits on its own branch of one repository per
//! hash. `X` sources are identical to each other and 85% similar to the
//! destination, `Y` sources 70%. A number is the percentage of the
//! destination's lines a source shares.

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::Stdio;

use tempfile::{TempDir, tempdir};

use crate::support::{Result, git, git_command, rgit, same};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const OPTIONS: &[&[&str]] = &[&["-M"], &["-C"], &["-C", "--find-copies-harder"]];
const LINES: usize = 40;

type Tree = Vec<(String, u32, Vec<u8>)>;

#[derive(Default)]
struct Case {
    before: Tree,
    after: Tree,
}

fn line(index: usize) -> String {
    format!("line {index} of the shared body text\n")
}

/// The destination text.
fn body() -> Vec<u8> {
    (0..LINES).map(line).collect::<String>().into_bytes()
}

/// The destination with its first `changed` lines replaced.
fn near(changed: usize, tag: &str) -> Vec<u8> {
    (0..LINES)
        .map(|index| {
            if index < changed {
                format!("{tag} {index}\n")
            } else {
                line(index)
            }
        })
        .collect::<String>()
        .into_bytes()
}

/// A file sharing `percent` of the destination's lines.
fn low(percent: usize, tag: &str) -> Vec<u8> {
    (0..LINES)
        .map(|index| {
            if index < LINES * percent / 100 {
                line(index)
            } else {
                format!("unique {tag} {index} filler text here\n")
            }
        })
        .collect::<String>()
        .into_bytes()
}

fn padded(mut text: Vec<u8>, size: usize) -> Vec<u8> {
    assert!(text.len() + 2 <= size);
    text.resize(size - 1, b'q');
    text.push(b'\n');
    text
}

impl Case {
    /// Sources `p<n>/<name>` in path order. `X`, `Y` and `D<n>` are deleted,
    /// `XM`, `YM` and `L<n>` modified, `XU` and `U<n>` unchanged. `@<name>`
    /// sets the basename.
    fn of(spec: &str) -> Self {
        let mut case = Self::default();
        case.put("keep.txt", b"k\n".to_vec(), true);
        for (index, token) in spec.split_whitespace().enumerate() {
            let (kind, name) = token.split_once('@').unwrap_or((token, "f.c"));
            let path = format!("p{index}/{name}");
            let tag = format!("s{index}");
            let (text, state) = match kind {
                "X" | "XM" | "XU" => (near(6, "changed"), &kind[1..]),
                "Y" | "YM" => (near(12, "other"), &kind[1..]),
                _ => {
                    let percent = kind[1..].parse().unwrap_or(0);
                    let state = match &kind[..1] {
                        "L" => "M",
                        "U" => "U",
                        _ => "",
                    };
                    (low(percent, &tag), state)
                }
            };
            case.source(&path, 0o100644, text, state);
        }
        case
    }

    fn source(&mut self, path: &str, mode: u32, text: Vec<u8>, state: &str) {
        self.before.push((path.to_owned(), mode, text.clone()));
        match state {
            "M" => self
                .after
                .push((path.to_owned(), mode, [text, b"tail\n".to_vec()].concat())),
            "U" => self.after.push((path.to_owned(), mode, text)),
            _ => {}
        }
    }

    fn put(&mut self, path: &str, text: Vec<u8>, both: bool) {
        if both {
            self.before.push((path.to_owned(), 0o100644, text.clone()));
        }
        self.after.push((path.to_owned(), 0o100644, text));
    }

    fn add(mut self, path: &str, text: Vec<u8>) -> Self {
        self.put(path, text, false);
        self
    }

    /// Replaces one source with a deleted entry of another type or size.
    fn deleted(mut self, index: usize, mode: u32, text: Vec<u8>) -> Self {
        let path = format!("p{index}/f.c");
        self.before.retain(|entry| entry.0 != path);
        self.after.retain(|entry| entry.0 != path);
        self.before.push((path, mode, text));
        self
    }

    fn to(self) -> Self {
        self.add("z/to.c", body())
    }
}

fn row(spec: &str) -> Case {
    Case::of(spec).to()
}

struct Repo {
    root: TempDir,
    cases: usize,
}

/// Imports every case as two commits on branch `c<n>` with one process.
fn repo(hash: &str, cases: &[Case]) -> Result<Repo> {
    let root = tempdir()?;
    git(
        root.path(),
        &["init", "-q", "-b", "main", "--object-format", hash],
    )?;
    let mut stream = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        for (message, tree) in [("before", &case.before), ("after", &case.after)] {
            let mut head = String::new();
            writeln!(head, "commit refs/heads/c{index}")?;
            writeln!(
                head,
                "committer Test <test@example.invalid> 1700000000 +0000"
            )?;
            writeln!(head, "data {}\n{message}\ndeleteall", message.len() + 1)?;
            stream.extend_from_slice(head.as_bytes());
            for (path, mode, text) in tree {
                let entry = format!("M {mode:o} inline {path}\ndata {}\n", text.len());
                stream.extend_from_slice(entry.as_bytes());
                stream.extend_from_slice(text);
                stream.push(b'\n');
            }
            stream.push(b'\n');
        }
    }
    let mut child = git_command(root.path())
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing piped stdin")?
        .write_all(&stream)?;
    assert!(child.wait()?.success(), "git fast-import failed");
    Ok(Repo {
        root,
        cases: cases.len(),
    })
}

impl Repo {
    fn same(&self, index: usize, options: &[&str], format: &[&str]) -> Result {
        let (old, new) = (format!("c{index}~1"), format!("c{index}"));
        let args = [&["diff"], options, format, &[old.as_str(), new.as_str()]].concat();
        same(self.root.path(), &args)
    }

    /// The raw diff of one case from C Git and from rgit.
    fn raw(&self, index: usize, options: &[&str]) -> Result<[String; 2]> {
        let (old, new) = (format!("c{index}~1"), format!("c{index}"));
        let args = [&["diff"], options, &["--raw", old.as_str(), new.as_str()]].concat();
        let expected = git(self.root.path(), &args)?;
        let actual = rgit(self.root.path(), &args)?;
        Ok([expected.stdout, actual.stdout].map(|out| String::from_utf8_lossy(&out).into_owned()))
    }
}

/// Compares every case under every option set with C Git.
fn compare(cases: &[Case], options: &[&[&str]]) -> Result {
    for hash in HASHES {
        let repo = repo(hash, cases)?;
        for index in 0..repo.cases {
            for option in options {
                repo.same(index, option, &["--raw"])?;
            }
        }
    }
    Ok(())
}

/// Returns each row twice: as written and with its modified low sources
/// deleted instead.
fn rows(specs: &[&str]) -> Vec<Case> {
    specs
        .iter()
        .flat_map(|spec| {
            let deleted = spec
                .split_whitespace()
                .map(|token| token.replacen('L', "D", 1))
                .collect::<Vec<_>>()
                .join(" ");
            [row(spec), row(&deleted)]
        })
        .collect()
}

const PROBED: &[&str] = &[
    "L10 L20 X L30 X",
    "L30 L20 X L10 X",
    "L10 L10 X L10 X",
    "X L10 L20 L30 X",
    "L10 L20 X L30 L40 X",
    "L10 X L20 L30 X",
    "L20 X L10 L30 X",
    "L10 X X L20 X",
    "L10 L20 X X",
    "L0 L0 X L0 X",
    "L10 L20 L30 L40 X L45 X",
    "X X L10 L20 L30",
    "L10 L20 L30 X X",
    "L10 L20 L30 L40 X X",
];

#[test]
fn tied_sources_pair_in_slot_order() -> Result {
    compare(&rows(PROBED), OPTIONS)
}

#[test]
fn modified_and_unchanged_sources_hold_slots_for_copies() -> Result {
    compare(
        &rows(&[
            "U10 U20 X U30 X",
            "U30 U20 X U10 X",
            "U10 U20 XU U30 XU",
            "U30 U20 XU U10 XU",
            "L10 L20 XM L30 XM",
            "L30 L20 XM L10 XM",
            "L30 L20 XM L10 X",
            "L10 L20 X L30 XM",
            "L10 L20 XM L30 X",
            "XM XM XM XM X",
            "XM XM XM X XM",
            "X XM XM XM XM",
            "XM XM X XM XM X",
            "XU XU XU XU X",
            "L10 L20 XM L30 X X",
            "L30 L20 X L10 X XM",
        ]),
        OPTIONS,
    )
}

#[test]
fn an_equal_newcomer_does_not_take_a_slot() -> Result {
    compare(
        &rows(&[
            "X X X X",
            "X X X X X",
            "X X X X X X",
            "X X X X X X X X X",
            "L10 L10 X L10 X X",
        ]),
        OPTIONS,
    )
}

#[test]
fn a_shared_basename_outranks_an_equal_score() -> Result {
    compare(
        &rows(&[
            "X X@to.c X@to.c",
            "X X X@to.c X@to.c",
            "X X X X@to.c X@to.c",
            "X X X X X@to.c X@to.c",
            "X X X X X X@to.c X@to.c",
            "L10@to.c L10@to.c X L10 X",
        ]),
        OPTIONS,
    )
}

#[test]
fn every_source_type_and_size_occupies_a_slot() -> Result {
    let big = [body(), low(0, "big"), low(0, "more")].concat();
    let small: Vec<u8> = (0..16).map(line).collect::<String>().into_bytes();
    let mut cases = Vec::new();
    for (mode, text) in [
        (0o120000, b"target".to_vec()),
        (0o100755, low(10, "exec")),
        (0o100644, Vec::new()),
        (0o100644, big.clone()),
        (0o100644, b"tiny\n".to_vec()),
    ] {
        let mut case = row("D10 D20 X D30 X");
        for index in [0, 1, 3] {
            let mut text = text.clone();
            if !text.is_empty() {
                text.push(b'0' + index as u8);
            }
            case = case.deleted(index, mode, text);
        }
        cases.push(case);
    }
    // A source whose size alone rules out the threshold ranks below one
    // that shares a tenth of the destination, in either position.
    for text in [big, small.clone()] {
        cases.push(row("D10 D20 X D10 X").deleted(0, 0o100644, text.clone()));
        cases.push(row("D10 D20 X D10 X").deleted(3, 0o100644, text));
    }
    // The size rule turns exactly where half of the larger file is missing.
    let size = body().len();
    for half in [size / 2 - 1, size / 2, size / 2 + 1] {
        cases.push(row("D10 D20 X D10 X").deleted(0, 0o100644, padded(small.clone(), half)));
    }
    for double in [size * 2 - 1, size * 2, size * 2 + 1] {
        cases.push(row("D10 D20 X D10 X").deleted(0, 0o100644, padded(body(), double)));
    }
    // An executable twin still ties with its regular twin.
    cases.push(row("D10 D20 X D30 X").deleted(4, 0o100755, near(6, "changed")));
    cases.push(row("D30 D20 X D10 X").deleted(2, 0o100755, near(6, "changed")));
    compare(&cases, OPTIONS)?;
    // The threshold moves the size rule with it.
    let big = [body(), low(0, "big"), low(0, "more")].concat();
    let case = [row("D10 D20 X D10 X").deleted(0, 0o100644, big)];
    for threshold in ["-M30%", "-M39%", "-M40%", "-M41%", "-M60%"] {
        compare(&case, &[&[threshold]])?;
    }
    Ok(())
}

#[test]
fn exact_renames_take_sources_out_of_rename_only_slots() -> Result {
    let twin = || near(6, "changed");
    compare(
        &[
            row("D10 D20 X D30 X")
                .add("y0/g.c", low(10, "s0"))
                .add("y1/g.c", low(20, "s1")),
            row("D30 D20 X D10 X")
                .add("y0/g.c", low(30, "s0"))
                .add("y1/g.c", low(20, "s1")),
            row("D30 D20 X D10 X").add("y3/g.c", low(10, "s3")),
            row("D10 D20 X D30 X").add("y/g.c", twin()),
            row("D30 D20 X D10 X").add("y/g.c", twin()),
            row("D10 D20 X D30 X")
                .add("y/g.c", twin())
                .add("y/h.c", twin()),
            row("D30 D20 X D10 X")
                .add("y/g.c", twin())
                .add("y/h.c", twin()),
            row("L10 L20 X L30 X")
                .add("y/g.c", twin())
                .add("y/h.c", twin()),
            row("L30 L20 X L10 X").add("y/g.c", twin()),
        ],
        OPTIONS,
    )
}

#[test]
fn ranking_uses_scores_finer_than_the_printed_percentage() -> Result {
    let size = body().len();
    // Both low sources print 9% and both near sources 85%.
    let hi = low(10, "hi");
    let lo = padded(low(10, "lo"), size + 80);
    let twin = near(6, "changed");
    let wider = padded(near(6, "changed"), size + 4);
    let mut pair = Case::default().to();
    pair.source("p0/f.c", 0o100644, wider.clone(), "");
    pair.source("p1/f.c", 0o100644, twin.clone(), "");
    let mut swapped = Case::default().to();
    swapped.source("p0/f.c", 0o100644, twin, "");
    swapped.source("p1/f.c", 0o100644, wider, "");
    compare(
        &[
            row("D10 D20 X D10 X")
                .deleted(0, 0o100644, hi.clone())
                .deleted(3, 0o100644, lo.clone()),
            row("D10 D20 X D10 X")
                .deleted(0, 0o100644, lo)
                .deleted(3, 0o100644, hi),
            pair,
            swapped,
        ],
        OPTIONS,
    )
}

#[test]
fn destinations_take_tied_sources_in_path_then_slot_order() -> Result {
    let two = |spec: &str| Case::of(spec).add("y/a.c", body()).to();
    let closer = [near(6, "changed"), b"one more line\n".to_vec()].concat();
    compare(
        &[
            two("X"),
            two("X X"),
            two("X X X"),
            two("D10 D20 X D30 X"),
            two("D30 D20 X D10 X"),
            two("D10 D20 X D30 X X").add("z/tp.c", body()),
            two("L10 L20 X L30 X"),
            two("L10 L20 XM L30 XM"),
            two("X X@a.c"),
            two("X@to.c X"),
            two("X@to.c X@to.c X X"),
            Case::of("X")
                .add("y/a.c", body())
                .add("z/to.c", closer.clone()),
            Case::of("X").add("y/a.c", closer).to(),
        ],
        OPTIONS,
    )
}

#[test]
fn name_status_and_summaries_report_the_same_pairs() -> Result {
    let cases = rows(&["L10 L20 X L30 X", "L10 L20 X L30 L40 X", "X X X X X"]);
    for hash in HASHES {
        let repo = repo(hash, &cases)?;
        for index in 0..repo.cases {
            for option in OPTIONS {
                repo.same(index, option, &["--name-status"])?;
                repo.same(index, option, &["--stat", "--summary"])?;
            }
        }
    }
    Ok(())
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Five to nine sources drawn from two families of identical files, unique
/// files under the threshold, unrelated and empty files and at most three
/// unique files closer than either family, against one to three destinations.
/// Each source is deleted, modified or unchanged.
fn seeded(seed: u64) -> Case {
    let mut random = SplitMix64(seed);
    let mut kinds: Vec<_> = (0..5 + random.below(5)).map(|_| random.below(16)).collect();
    // A family of one is a unique file, and those stay above every family.
    if kinds.iter().filter(|kind| (6..=7).contains(*kind)).count() == 1 {
        for kind in kinds.iter_mut().filter(|kind| (6..=7).contains(*kind)) {
            *kind = 0;
        }
    }
    let mut case = Case::default();
    case.put("keep.txt", b"k\n".to_vec(), true);
    let mut closer = 0;
    for (index, kind) in kinds.into_iter().enumerate() {
        let tag = format!("s{index}");
        let text = match kind {
            0..=5 => near(6, "changed"),
            6..=7 => near(12, "other"),
            8..=12 => low([0, 10, 20, 30, 40, 45][random.below(6)], &tag),
            13 => format!("nothing shared {index}\n").repeat(30).into_bytes(),
            _ if closer < 3 => {
                closer += 1;
                near(closer, &tag)
            }
            _ => Vec::new(),
        };
        let state = ["", "", "", "M", "M", "U"][random.below(6)];
        case.source(&format!("p{index}/f.c"), 0o100644, text, state);
    }
    for index in 0..1 + random.below(3) {
        let mut text = body();
        if random.below(2) == 0 {
            text.extend_from_slice(format!("ending {index}\n").as_bytes());
        }
        case.put(&format!("z/to{index}.c"), text, false);
    }
    case
}

#[test]
fn seeded_source_mixes_match_c_git() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(40);
    let cases: Vec<_> = (0..runs).map(seeded).collect();
    for hash in HASHES {
        let repo = repo(hash, &cases)?;
        for seed in 0..repo.cases {
            for option in OPTIONS {
                let [expected, actual] = repo.raw(seed, option)?;
                assert_eq!(actual, expected, "seed {seed} with {hash} and {option:?}");
            }
        }
    }
    Ok(())
}
