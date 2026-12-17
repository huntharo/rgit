use rgit_kernel::{
    merge::{BlobPlan, Entry, EntryPlan, MergeError, Stages, merge_blob, resolve_entry},
    oid::Oid,
};

fn leaf(mode: u32, object: u8) -> Entry {
    Entry {
        mode,
        oid: Oid::Sha1([object; 20]),
    }
}

#[test]
fn entry_plan_preserves_stages_and_merges_an_independent_mode_change() {
    let base = Some(leaf(0o100644, 1));
    let mode = Some(leaf(0o100755, 1));
    let edit = Some(leaf(0o100644, 2));
    let conflict = Stages {
        base,
        ours: edit,
        theirs: None,
    };
    assert_eq!(resolve_entry(conflict), EntryPlan::Unmerged(conflict));
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: base,
            theirs: None
        }),
        EntryPlan::Resolved(None)
    );
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: mode,
            theirs: edit
        }),
        EntryPlan::Resolved(Some(leaf(0o100755, 2)))
    );
    let new_mode = Stages {
        base: None,
        ours: mode,
        theirs: edit,
    };
    assert_eq!(resolve_entry(new_mode), EntryPlan::Unmerged(new_mode));
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: edit,
            theirs: edit
        }),
        EntryPlan::Resolved(edit)
    );
}

#[test]
fn line_merge_keeps_disjoint_edits_and_marks_overlapping_edits() {
    let merge = |base, ours, theirs| merge_blob(base, ours, theirs, b"HEAD", b"other");

    assert_eq!(
        merge(b"a\nb\nc\n", b"left\nb\nc\n", b"a\nb\nright\n"),
        Ok(BlobPlan::Clean(b"left\nb\nright\n".to_vec()))
    );
    assert_eq!(
        merge(b"a\nb\nc\n", b"a\nleft\nc", b"a\nright\nc"),
        Ok(BlobPlan::Conflict(
            b"a\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> other\nc".to_vec()
        ))
    );
    assert_eq!(
        merge(b"a\nb\n", b"same\na\nb\n", b"same\na\nlast\n"),
        Ok(BlobPlan::Clean(b"same\na\nlast\n".to_vec()))
    );
    assert_eq!(
        merge(b"", b"left", b"right"),
        Ok(BlobPlan::Conflict(
            b"<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> other\n".to_vec()
        ))
    );
    assert_eq!(
        merge(b"base\0", b"ours\0", b"theirs\0"),
        Ok(BlobPlan::BinaryConflict)
    );
    assert_eq!(
        merge(b"base\0", b"base\0", b"theirs\0"),
        Ok(BlobPlan::Clean(b"theirs\0".to_vec()))
    );
    assert!(matches!(
        merge(&b"a\n".repeat(4000), &b"b\n".repeat(4000), b"theirs"),
        Ok(BlobPlan::Conflict(_))
    ));
}

#[test]
fn high_distance_repeated_lines_exhaust_the_search_budget() {
    // Neither symbol is rare. The reversed runs share at most 100 lines in
    // order, so the edit distance is 8192. Before meeting at depth 4096,
    // the two waves visit 4096 * 4097 diagonals, over 16 million steps.
    // The unequal lengths keep the old matrix below 16 million cells.
    let base = [b"a\n".repeat(6144), b"b\n".repeat(100)].concat();
    let ours = [b"b\n".repeat(2048), b"a\n".repeat(100)].concat();
    assert!(matches!(
        merge_blob(&base, &ours, b"other\n", b"HEAD", b"side"),
        Err(MergeError::LineWorkLimit)
    ));
}

mod strategy_options {
    use rgit_kernel::merge::{
        BlobOptions, BlobPlan, Favor, LineSpace, merge_blob, merge_blob_with_options,
    };

    fn options(favor: Favor, space: LineSpace) -> BlobOptions {
        BlobOptions {
            favor,
            space,
            ..BlobOptions::default()
        }
    }

    fn merged(base: &[u8], ours: &[u8], theirs: &[u8], favor: Favor, space: LineSpace) -> BlobPlan {
        match merge_blob_with_options(
            base,
            ours,
            theirs,
            b"ours",
            b"theirs",
            options(favor, space),
        ) {
            Ok(plan) => plan,
            Err(error) => panic!("bounded merge failed: {error:?}"),
        }
    }

    /// Independent oracle: resolve every conflict block of the default
    /// output by keeping one side, as `-X ours` / `-X theirs` must.
    fn resolve_markers(conflicted: &[u8], keep_ours: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut state = 0; // 0 outside, 1 ours, 2 theirs
        for line in conflicted.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(b"<<<<<<< ") && state == 0 {
                state = 1;
            } else if line == b"=======\n" && state == 1 {
                state = 2;
            } else if line.starts_with(b">>>>>>> ") && state == 2 {
                state = 0;
            } else if state == 0 || (state == 1) == keep_ours {
                out.extend_from_slice(line);
            }
        }
        out
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }

        fn edit(&mut self, base: &[Vec<u8>], tag: &str) -> Vec<Vec<u8>> {
            let mut lines = Vec::new();
            for (index, line) in base.iter().enumerate() {
                match self.next(6) {
                    0 => {}
                    1 => lines.push(format!("{tag}{index}\n").into_bytes()),
                    2 => {
                        lines.push(line.clone());
                        lines.push(format!("{tag}+{index}\n").into_bytes());
                    }
                    _ => lines.push(line.clone()),
                }
            }
            lines
        }
    }

    #[test]
    fn favor_options_equal_marker_resolution_of_the_default_merge() {
        let mut rng = Lcg(0x5eed_0483);
        for _ in 0..2_000 {
            let len = 1 + rng.next(12) as usize;
            let base: Vec<Vec<u8>> = (0..len).map(|i| format!("b{i}\n").into_bytes()).collect();
            let ours = rng.edit(&base, "o");
            let theirs = rng.edit(&base, "t");
            let (base, ours, theirs) = (base.concat(), ours.concat(), theirs.concat());
            let default = merged(&base, &ours, &theirs, Favor::None, LineSpace::Exact);
            let reference = merge_blob(&base, &ours, &theirs, b"ours", b"theirs");
            assert_eq!(
                Ok(&default),
                reference.as_ref(),
                "options must not change default"
            );
            for (favor, keep_ours) in [(Favor::Ours, true), (Favor::Theirs, false)] {
                let resolved = merged(&base, &ours, &theirs, favor, LineSpace::Exact);
                let expected = match &default {
                    BlobPlan::Clean(data) => data.clone(),
                    BlobPlan::Conflict(data) => resolve_markers(data, keep_ours),
                    BlobPlan::BinaryConflict => unreachable!("text fixture"),
                };
                assert_eq!(resolved, BlobPlan::Clean(expected), "{favor:?}");
            }
        }
    }

    #[test]
    fn whitespace_only_sides_yield_the_other_file_and_real_edits_combine() {
        let mut rng = Lcg(0x0483_5eed);
        for _ in 0..1_000 {
            let len = 1 + rng.next(10) as usize;
            let base: Vec<Vec<u8>> = (0..len)
                .map(|i| format!("word {i} tail\n").into_bytes())
                .collect();
            let reformat = |line: &[u8], rng: &mut Lcg, space: LineSpace| -> Vec<u8> {
                let text = std::str::from_utf8(line).unwrap_or_default();
                let body = text.trim_end_matches('\n');
                match (space, rng.next(3)) {
                    (_, 0) => line.to_vec(),
                    (LineSpace::AtEol, _) => format!("{body} \t\r\n").into_bytes(),
                    (LineSpace::Change, _) => {
                        format!("{}\n", body.replace(' ', " \t ")).into_bytes()
                    }
                    _ => format!("{}\n", body.replace(' ', "")).into_bytes(),
                }
            };
            for space in [LineSpace::AtEol, LineSpace::Change, LineSpace::All] {
                let ours: Vec<Vec<u8>> =
                    base.iter().map(|l| reformat(l, &mut rng, space)).collect();
                let mut theirs = base.clone();
                let target = rng.next(len as u64) as usize;
                theirs[target] = b"substantive change\n".to_vec();
                // Our side has no whitespace-significant edit, so Git takes theirs.
                let result = merged(
                    &base.concat(),
                    &ours.concat(),
                    &theirs.concat(),
                    Favor::None,
                    space,
                );
                assert_eq!(result, BlobPlan::Clean(theirs.concat()), "{space:?}");
                // With a real edit of our own elsewhere, unchanged regions keep
                // our bytes and their edit still applies.
                if len > 2 {
                    let mine = (target + 2) % len;
                    let mut edited = ours.clone();
                    edited[mine] = b"our own edit\n".to_vec();
                    let mut expected = edited.clone();
                    expected[target] = theirs[target].clone();
                    if mine.abs_diff(target) > 1 {
                        let result = merged(
                            &base.concat(),
                            &edited.concat(),
                            &theirs.concat(),
                            Favor::None,
                            space,
                        );
                        assert_eq!(result, BlobPlan::Clean(expected.concat()), "{space:?} both");
                    }
                }
                // Whitespace-only edits on their side resolve to our bytes.
                let result = merged(
                    &base.concat(),
                    &base.concat(),
                    &ours.concat(),
                    Favor::None,
                    space,
                );
                assert_eq!(result, BlobPlan::Clean(ours.concat()), "{space:?} theirs");
                let swapped = merged(
                    &base.concat(),
                    &ours.concat(),
                    &base.concat(),
                    Favor::None,
                    space,
                );
                assert_eq!(swapped, BlobPlan::Clean(ours.concat()), "{space:?} ours");
            }
        }
    }

    #[test]
    fn binary_conflicts_honor_the_favored_side() {
        let (base, ours, theirs) = (
            b"\0base".as_slice(),
            b"\0ours".as_slice(),
            b"\0theirs".as_slice(),
        );
        assert_eq!(
            merged(base, ours, theirs, Favor::None, LineSpace::Exact),
            BlobPlan::BinaryConflict
        );
        assert_eq!(
            merged(base, ours, theirs, Favor::Ours, LineSpace::Exact),
            BlobPlan::Clean(ours.to_vec())
        );
        assert_eq!(
            merged(base, ours, theirs, Favor::Theirs, LineSpace::All),
            BlobPlan::Clean(theirs.to_vec())
        );
    }
}
