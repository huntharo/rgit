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
