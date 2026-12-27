//! PWR-1073. Line selection model and deterministic work bounds.
use crate::common::Result;
use rgit_core::grep::{Binary, Options, Query, no_index_with_options, with_worktree_stats};
use std::{fs, path::Path};

fn scan(root: &Path, whole: bool) -> Result<Vec<(usize, bool, bool)>> {
    let query = Query {
        binary: Binary::Text,
        threads: 1,
        recurse_submodules: false,
        patterns: &[b"hit".to_vec()],
        fixed: true,
        extended: false,
        ignore_case: false,
        invert: false,
        word: false,
        without_match: false,
        summary: false,
        before: 0,
        after: 0,
        paths: &[],
        revisions: &[],
    };
    let options = Options {
        show_function: !whole,
        function_context: whole,
        ..Options::default()
    };
    let mut result = Vec::new();
    no_index_with_options(root, &query, &options, |file| {
        assert_eq!(file.count, file.lines.iter().filter(|l| l.selected).count());
        result.extend(
            file.lines
                .into_iter()
                .map(|l| (l.number, l.selected, l.function)),
        );
        Ok(())
    })?;
    Ok(result)
}

#[test]
fn header_and_body_selection_matches_an_interval_union_model() -> Result {
    let dir = tempfile::tempdir()?;
    let mut seed = 1073_u32;
    for _ in 0..32 {
        let lines: Vec<_> = (0..48)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                [
                    "Header",
                    "Header hit",
                    "  hit",
                    "// docs",
                    "  x",
                    "",
                    "  ",
                    "}",
                ][(seed >> 29) as usize]
            })
            .collect();
        fs::write(dir.path().join("file"), lines.join("\n") + "\n")?;
        let header = |n: usize| lines[n].starts_with('H');
        let blank = |n: usize| lines[n].trim().is_empty();
        for whole in [false, true] {
            // Independent oracle: search in both directions per hit and
            // form a set union, with selected lines taking priority.
            let mut rows = vec![false; lines.len()];
            for (i, _) in lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.contains("hit"))
            {
                rows[i] = true;
                if whole {
                    let h = (0..=i).rev().find(|&n| header(n));
                    let start = (0..h.unwrap_or(0))
                        .rev()
                        .find(|&n| blank(n) || header(n))
                        .map_or(0, |n| n + 1);
                    let mut end = (i + 1..lines.len())
                        .find(|&n| header(n))
                        .unwrap_or(lines.len());
                    while end > i + 1 && blank(end - 1) {
                        end -= 1;
                    }
                    rows[start..end].fill(true);
                } else if let Some(h) = (0..i).rev().find(|&n| header(n)) {
                    rows[h] = true;
                }
            }
            let expected: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(_, keep)| **keep)
                .map(|(n, _)| {
                    let hit = lines[n].contains("hit");
                    (n + 1, hit, !hit && header(n))
                })
                .collect();
            assert_eq!(scan(dir.path(), whole)?, expected, "{whole} {lines:?}");
        }
    }
    Ok(())
}

#[test]
fn dense_hits_classify_each_line_once() -> Result {
    let dir = tempfile::tempdir()?;
    for count in [100, 1000, 10000] {
        fs::write(
            dir.path().join("file"),
            format!("// doc\nHeader\n{}", "  hit\n".repeat(count)),
        )?;
        for whole in [true, false] {
            let (rows, work) = with_worktree_stats(|| scan(dir.path(), whole));
            assert_eq!(rows?.len(), count + 1 + usize::from(whole));
            assert_eq!(work.function_lines, count + 2);
        }
    }
    Ok(())
}

#[test]
fn compact_summary_classifies_both_endpoints() {
    use rgit_core::{
        ObjectId,
        diff_plumbing::{DiffEndpoint, RawDiff},
        store::HashKind,
    };
    let endpoint = |mode| {
        (mode != 0).then_some(DiffEndpoint {
            mode,
            id: ObjectId::null(HashKind::Sha1),
        })
    };
    let modes = [0, 0o100644, 0o100755, 0o120000, 0o160000];
    let labels = [
        ["", " (new)", " (new +x)", " (new +l)", " (new)"],
        [" (gone)", "", " (mode +x)", " (mode +l)", ""],
        [" (gone)", " (mode -x)", "", " (mode +l)", ""],
        [" (gone)", " (mode -l)", " (mode -l)", "", " (mode -l)"],
        [" (gone)", "", "", " (mode +l)", ""],
    ];
    for (i, old) in modes.into_iter().enumerate() {
        for (j, new) in modes.into_iter().enumerate() {
            let row = RawDiff {
                path: Vec::new(),
                from: None,
                old: endpoint(old),
                new: endpoint(new),
                status: b'M',
                similarity: None,
                stat: None,
            };
            assert_eq!(
                row.compact_summary(),
                labels[i][j].as_bytes(),
                "{old:o} -> {new:o}"
            );
        }
    }
}

#[test]
fn word_regex_spans_use_new_gaps_and_keep_inner_punctuation() -> Result {
    use rgit_core::{
        diff_options::WordSegment::{Added, Common, Removed},
        grep::WordRegex,
    };
    let mut re = WordRegex::compile(b"[a-z]+", false)?;
    assert_eq!(
        re.segments(b"a old-words! c\n", b"a  3 new/keys. c\n", None)?,
        [
            Common(b"a  3 ".to_vec()),
            Removed(b"old-words".to_vec()),
            Added(b"new/keys".to_vec()),
            Common(b". c\n".to_vec())
        ]
    );
    let mut dot = WordRegex::compile(b".", true)?;
    assert_eq!(
        dot.segments("aé".as_bytes(), "aê".as_bytes(), None)?,
        [
            Common(b"a".to_vec()),
            Removed("é".as_bytes().to_vec()),
            Added("ê".as_bytes().to_vec())
        ]
    );
    assert!(WordRegex::compile(b"[", false).is_err());
    // Git's empty ERE is invalid on Darwin. Where accepted, it selects
    // no words, so the entire new line is an unchanged gap.
    let empty = WordRegex::compile(b"", false);
    if cfg!(target_vendor = "apple") {
        assert!(empty.is_err());
    } else {
        assert_eq!(
            empty?.segments(b"old\n", b"new\n", None)?,
            [Common(b"new\n".to_vec())]
        );
    }
    Ok(())
}

#[test]
fn word_regex_agrees_with_whitespace_driver_and_bounds_repeated_search() -> Result {
    use rgit_core::{diff_options::word_segments, grep::WordRegex};
    let mut seed = 7_u32;
    let mut sentence = || {
        let mut bytes = Vec::new();
        for _ in 0..20 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push(b"abc!  \t\n"[(seed >> 29) as usize]);
        }
        bytes
    };
    let mut words = WordRegex::compile(b"[^[:space:]]+", false)?;
    for _ in 0..64 {
        let (old, new) = (sentence(), sentence());
        assert_eq!(
            words.segments(&old, &new, None)?,
            word_segments(&old, &new, None)
        );
    }
    for size in [100, 1000, 10000] {
        let block = b"x\n \n".repeat(size);
        for pattern in [b"[[:space:]]+".as_slice(), b"x*"] {
            let mut re = WordRegex::compile(pattern, false)?;
            let _ = re.segments(b"", &block, None)?;
            assert!(
                re.work() > 0 && re.work() <= 12 * block.len(),
                "{}",
                re.work()
            );
        }
    }
    Ok(())
}

#[test]
fn review_long_word_suffixes_share_work() -> Result {
    use rgit_core::grep::WordRegex;
    for n in [128, 256, 512, 32768] {
        let mut re = WordRegex::compile(b"a.*z|a", false)?;
        let text = vec![b'a'; n];
        let result = re.segments(b"", &text, None)?;
        assert_eq!(result, [rgit_core::diff_options::WordSegment::Added(text)]);
        eprintln!("{n} bytes: {} transitions", re.work());
        assert!(
            (n..=20 * n).contains(&re.work()),
            "n={n}, work={}",
            re.work()
        );
    }
    Ok(())
}

#[test]
fn review_utf8_compound_words_keep_character_boundaries() -> Result {
    use rgit_core::diff_options::WordSegment::{Added, Common, Removed};
    use rgit_core::grep::WordRegex;
    for (before, after) in [("é", "ê"), ("駅", "馬"), ("🐈", "🐉")] {
        let old = format!("a{before}");
        let new = format!("a{after}");
        for expr in [b".|x".as_slice(), b"(.)", b"[^x]", b"."] {
            let mut re = WordRegex::compile(expr, true)?;
            assert_eq!(
                re.segments(old.as_bytes(), new.as_bytes(), None)?,
                [
                    Common(b"a".to_vec()),
                    Removed(before.as_bytes().to_vec()),
                    Added(after.as_bytes().to_vec())
                ]
            );
        }
    }
    Ok(())
}
