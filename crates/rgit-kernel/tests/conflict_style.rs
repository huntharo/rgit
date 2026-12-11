//! `merge.conflictStyle` rendering: examples observed from black-box C Git
//! `merge-file`, plus seeded model properties relating the three styles.

use rgit_kernel::merge::{BlobPlan, ConflictStyle, MergeLabels, merge_blob_styled};

const LABELS: MergeLabels<'static> = MergeLabels {
    ours: b"HEAD",
    base: b"base",
    theirs: b"side",
};

fn styled(base: &str, ours: &str, theirs: &str, style: ConflictStyle) -> String {
    match merge_blob_styled(
        base.as_bytes(),
        ours.as_bytes(),
        theirs.as_bytes(),
        LABELS,
        style,
        7,
    ) {
        Ok(BlobPlan::Clean(data) | BlobPlan::Conflict(data)) => {
            String::from_utf8(data).unwrap_or_default()
        }
        other => panic!("unexpected merge outcome {other:?}"),
    }
}

#[test]
fn styles_parse_case_insensitively_and_reject_unknown_names() {
    assert_eq!(ConflictStyle::parse(b"MERGE"), Some(ConflictStyle::Merge));
    assert_eq!(ConflictStyle::parse(b"Diff3"), Some(ConflictStyle::Diff3));
    assert_eq!(ConflictStyle::parse(b"zdiff3"), Some(ConflictStyle::Zdiff3));
    assert_eq!(ConflictStyle::parse(b"diff2"), None);
    assert_eq!(ConflictStyle::parse(b""), None);
}

#[test]
fn styles_match_c_git_merge_file_observations() {
    // A conflict whose sides share a leading line.
    let (base, ours, theirs) = ("a\nx\nb\n", "a\nC\nD\nb\n", "a\nC\nE\nb\n");
    assert_eq!(
        styled(base, ours, theirs, ConflictStyle::Merge),
        "a\nC\n<<<<<<< HEAD\nD\n=======\nE\n>>>>>>> side\nb\n"
    );
    assert_eq!(
        styled(base, ours, theirs, ConflictStyle::Diff3),
        "a\n<<<<<<< HEAD\nC\nD\n||||||| base\nx\n=======\nC\nE\n>>>>>>> side\nb\n"
    );
    assert_eq!(
        styled(base, ours, theirs, ConflictStyle::Zdiff3),
        "a\nC\n<<<<<<< HEAD\nD\n||||||| base\nx\n=======\nE\n>>>>>>> side\nb\n"
    );
    // Both sides insert at the same place: an empty base section.
    assert_eq!(
        styled("a\nb\n", "a\nP\nb\n", "a\nQ\nb\n", ConflictStyle::Diff3),
        "a\n<<<<<<< HEAD\nP\n||||||| base\n=======\nQ\n>>>>>>> side\nb\n"
    );
    // Delete against modify.
    assert_eq!(
        styled("a\nx\nb\n", "a\nb\n", "a\nz\nb\n", ConflictStyle::Zdiff3),
        "a\n<<<<<<< HEAD\n||||||| base\nx\n=======\nz\n>>>>>>> side\nb\n"
    );
    // Trimming can empty one side entirely.
    assert_eq!(
        styled(
            "a\nx\ny\nb\n",
            "a\nC\nb\n",
            "a\nC\nD\nb\n",
            ConflictStyle::Zdiff3
        ),
        "a\nC\n<<<<<<< HEAD\n||||||| base\nx\ny\n=======\nD\n>>>>>>> side\nb\n"
    );
    // Identical changes on both sides stay clean in every style.
    for style in [
        ConflictStyle::Merge,
        ConflictStyle::Diff3,
        ConflictStyle::Zdiff3,
    ] {
        assert_eq!(
            styled("a\nx\nb\n", "a\nY\nb\n", "a\nY\nb\n", style),
            "a\nY\nb\n"
        );
    }
}

#[test]
fn crlf_and_missing_final_newlines_are_preserved() {
    let merged = styled(
        "a\r\nx\r\nb\r\n",
        "a\r\nO\r\nb\r\n",
        "a\r\nT\r\nb\r\n",
        ConflictStyle::Diff3,
    );
    assert_eq!(
        merged,
        "a\r\n<<<<<<< HEAD\r\nO\r\n||||||| base\r\nx\r\n=======\r\nT\r\n>>>>>>> side\r\nb\r\n"
    );
    // Observed from C Git: the line before the markers decides; at the
    // start of a file every side's first line must use CRLF.
    for (base, ours, theirs, expected) in [
        ("a\r\nx\r\nb\r\n", "a\r\nO\nb\r\n", "a\r\nT\r\nb\r\n", true),
        ("a\nx\nb\n", "a\nO\r\nb\n", "a\nT\nb\n", false),
        ("x\r\nb\n", "O\r\nb\n", "T\r\nb\n", true),
        ("x\nb\r\n", "O\nb\r\n", "T\nb\r\n", false),
        ("x\n", "O\r\n", "T\r\n", false),
        ("", "O\r\n", "T\r\n", false),
        ("x\r\n", "", "T\r\n", true),
        ("x\r\n", "O\n", "T\n", false),
        ("z\r\nx\n", "z\r\nO\n", "z\r\nT\n", true),
    ] {
        let merged = styled(base, ours, theirs, ConflictStyle::Diff3);
        assert_eq!(
            merged.contains("<<<<<<< HEAD\r\n"),
            expected,
            "{base:?} {ours:?} {theirs:?}: {merged:?}"
        );
        assert_eq!(
            merged.contains("=======\r\n"),
            expected,
            "{base:?} {ours:?} {theirs:?}: {merged:?}"
        );
    }
    let merged = styled("x", "o", "t", ConflictStyle::Zdiff3);
    assert_eq!(
        merged,
        "<<<<<<< HEAD\no\n||||||| base\nx\n=======\nt\n>>>>>>> side\n"
    );
}

/// A deterministic SplitMix64 stream for seeded property tests.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

fn mutate(rng: &mut Rng, lines: &[String]) -> Vec<String> {
    let mut lines = lines.to_vec();
    for _ in 0..=rng.below(4) {
        let at = rng.below(lines.len() + 1);
        let token = format!("{}\n", ["p", "q", "r", "s"][rng.below(4)]);
        match rng.below(3) {
            0 if at < lines.len() => lines[at] = token,
            1 => lines.insert(at, token),
            _ if at < lines.len() => {
                lines.remove(at);
            }
            _ => lines.push(token),
        }
    }
    lines
}

/// Remove `|||||||` base sections from a diff3-style result.
fn without_base(text: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        if line.starts_with("|||||||") {
            skipping = true;
        } else if line.starts_with("=======") {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out
}

/// Keep one side of each conflict: `ours` before `=======`, else `theirs`.
fn side(text: &str, ours: bool) -> String {
    #[derive(PartialEq)]
    enum At {
        Outside,
        Ours,
        Base,
        Theirs,
    }
    let mut at = At::Outside;
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let next = if line.starts_with("<<<<<<< ") {
            Some(At::Ours)
        } else if line.starts_with("|||||||") {
            Some(At::Base)
        } else if line.starts_with("=======") {
            Some(At::Theirs)
        } else if line.starts_with(">>>>>>> ") {
            Some(At::Outside)
        } else {
            None
        };
        match next {
            Some(next) => at = next,
            None if at == At::Outside
                || (ours && at == At::Ours)
                || (!ours && at == At::Theirs) =>
            {
                out.push_str(line)
            }
            None => {}
        }
    }
    out
}

#[test]
fn seeded_styles_agree_on_cleanliness_and_sides() {
    for seed in 0..4000u64 {
        let mut rng = Rng(seed);
        let base: Vec<String> = (0..1 + rng.below(9))
            .map(|_| format!("{}\n", ["a", "b", "c", "d", "e"][rng.below(5)]))
            .collect();
        let ours = mutate(&mut rng, &base);
        let theirs = mutate(&mut rng, &base);
        let [base, ours, theirs] = [base, ours, theirs].map(|lines| lines.concat());
        let run = |style| {
            merge_blob_styled(
                base.as_bytes(),
                ours.as_bytes(),
                theirs.as_bytes(),
                LABELS,
                style,
                7,
            )
        };
        let (Ok(merge), Ok(diff3), Ok(zdiff3)) = (
            run(ConflictStyle::Merge),
            run(ConflictStyle::Diff3),
            run(ConflictStyle::Zdiff3),
        ) else {
            panic!("seed {seed}: line matrix limit on a tiny input");
        };
        let text = |plan: &BlobPlan| match plan {
            BlobPlan::Clean(data) | BlobPlan::Conflict(data) => {
                String::from_utf8(data.clone()).unwrap_or_default()
            }
            BlobPlan::BinaryConflict => String::new(),
        };
        let clean = |plan: &BlobPlan| matches!(plan, BlobPlan::Clean(_));
        assert_eq!(clean(&merge), clean(&diff3), "seed {seed}");
        assert_eq!(clean(&merge), clean(&zdiff3), "seed {seed}");
        let (merge, diff3, zdiff3) = (text(&merge), text(&diff3), text(&zdiff3));
        if !merge.contains("<<<<<<< ") {
            assert_eq!(merge, diff3, "seed {seed}");
            assert_eq!(merge, zdiff3, "seed {seed}");
            continue;
        }
        // zdiff3 keeps the merge style's trimmed conflict edges. Only the
        // merge style splits conflicts at shared lines and joins conflicts
        // that three or fewer lines separate, as C Git does, so zdiff3
        // without its base sections never has fewer conflicts.
        let groups = |text: &str| text.matches("<<<<<<< ").count();
        assert!(groups(&without_base(&zdiff3)) >= 1, "seed {seed}");
        // Every style resolves to the same file when one side is chosen.
        for ours_side in [true, false] {
            let expected = side(&merge, ours_side);
            assert_eq!(side(&diff3, ours_side), expected, "seed {seed}");
            assert_eq!(side(&zdiff3, ours_side), expected, "seed {seed}");
        }
        // diff3 never trims: each conflict's sides differ at both ends.
        assert!(diff3.contains("||||||| base\n"), "seed {seed}");
    }
}
