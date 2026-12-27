//! Small independent models for revision and change selection.
use crate::common::{Result, git};
use rgit_core::{BStr, DiffSource, Repository, store::discover::Selection};
use std::fs;

#[test]
fn bare_attribute_tree_and_blame_origins_are_independent_of_the_checkout() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
    for name in ["before", "after"] {
        fs::write(
            root.join("test.c"),
            format!("void task(void)\n{{\nretry:\n\n\n\n\t{name}();\n}}\n"),
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", name])?;
    }
    let bare = tempfile::tempdir()?;
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            ".",
            bare.path().to_str().ok_or("path")?,
        ],
    )?;
    for dir in [root, bare.path()] {
        let repo = Repository::discover_history(dir)?;
        let head = BStr::new("HEAD");
        let source = DiffSource::Trees(BStr::new("HEAD^"), head);
        for explicit in [false, true] {
            let selection = Selection {
                start: dir.to_owned(),
                attr_source: explicit.then(|| b"HEAD".to_vec()),
                ..Default::default()
            };
            let patch = selection.run(|| repo.diff_selected(source, &[], true))?.1;
            let heading = if explicit || dir == root {
                "@@ void task(void)"
            } else {
                "@@ retry:"
            };
            assert!(std::str::from_utf8(&patch)?.contains(heading));
        }
        let id = repo.resolve(head)?;
        for first in 1..=7 {
            let blame = repo.blame(Some(head), b"test.c", Some(first..=7))?;
            assert_eq!(blame.lines.len(), 8 - first);
            for line in blame.lines {
                let origin = &blame.origins[line.origin];
                assert_eq!(origin.boundary, line.final_number != 7);
                assert_eq!(origin.id == id, !origin.boundary);
                assert_eq!(repo.abbreviate(origin.id)?.len(), 7);
            }
        }
    }
    Ok(())
}

#[test]
fn status_filter_matches_an_independent_subset_model() -> Result {
    use rgit_core::diff_options::DiffFilter;
    let statuses = b"ACDMRTUXB";
    for spelling in [
        "M", "R", "AM", "d", "dr", "ADm", "R*", "D*", "CMT", "ab", "T", "u",
    ] {
        let filter = DiffFilter::parse(spelling)?;
        let predicate = |code: &u8| {
            let included = !spelling.bytes().any(|b| b.is_ascii_uppercase())
                || spelling.as_bytes().contains(code);
            included && !spelling.as_bytes().contains(&code.to_ascii_lowercase())
        };
        for mask in 0..1 << statuses.len() {
            let mut rows: Vec<_> = statuses
                .iter()
                .enumerate()
                .filter_map(|(i, &code)| (mask & (1 << i) != 0).then_some(code))
                .collect();
            let expected = if spelling.contains('*') && rows.iter().any(predicate) {
                rows.clone()
            } else {
                rows.iter().copied().filter(predicate).collect()
            };
            filter.retain(&mut rows, |&code| code);
            assert_eq!(rows, expected, "{spelling} {mask}");
        }
    }
    assert!(DiffFilter::parse("Z").is_err());
    Ok(())
}
