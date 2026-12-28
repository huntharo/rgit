//! Git-generated unified patches can contain NULs in source bytes.
use crate::common::{Result, git};
use rgit_core::{
    Repository,
    patch_exchange::{ApplyInput, ParseOptions, parse},
    write::ApplyTarget,
};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn forced_utf16_diff_requires_both_blob_ids_before_publication() -> Result {
    let resource = |value| {
        format!("\u{feff}VERSIONINFO\r\nVALUE {value}\r\n")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        fs::write(root.join(".gitattributes"), b"*.rc diff\n")?;
        fs::write(root.join("a"), b"before\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        let path = root.join("z.rc");
        let repo = Repository::discover(root)?;
        // PowerToys adds a UTF-16LE resource, then edits its first lines.
        for version in [1, 2] {
            let data = resource(version);
            fs::write(&path, &data)?;
            fs::write(root.join("a"), format!("revision {version}\n"))?;
            git(root, &["add", "."])?;
            let expected = git(root, &["write-tree"])?.stdout;
            let patch = git(root, &["diff", "--cached", "--binary", "--full-index"])?.stdout;
            assert!(patch.windows(3).any(|w| w == b"V\0E"));
            git(root, &["reset", "--hard", "-q"])?;
            let index = fs::read(root.join(".git/index"))?;
            let before = fs::read(root.join("a"))?;
            let old = fs::read(&path).ok();
            let start = patch
                .windows(6)
                .rposition(|w| w == b"index ")
                .ok_or("missing index")?
                + 6;
            let end = start
                + patch[start..]
                    .windows(2)
                    .position(|w| w == b"..")
                    .ok_or("missing ids")?
                + 2;
            for pos in [start, end] {
                let mut bad = patch.clone();
                bad[pos] = if bad[pos] == b'0' { b'1' } else { b'0' };
                let patches = parse(&bad, 1, false)?;
                assert!(
                    repo.apply_patches(&patches, ApplyTarget::Both, false)
                        .is_err()
                );
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(fs::read(root.join("a"))?, before);
                assert_eq!(fs::read(&path).ok(), old);
                assert!(!root.join(".git/index.lock").exists());
                assert!(!root.join(".git/rgit-apply").exists());
            }
            repo.apply_patches(&parse(&patch, 1, false)?, ApplyTarget::Both, false)?;
            assert_eq!(fs::read(&path)?, data);
            assert_eq!(git(root, &["write-tree"])?.stdout, expected);
            repo.apply_patches(&parse(&patch, 1, true)?, ApplyTarget::Both, false)?;
            assert_eq!(fs::read(&path).ok(), old);
            assert_eq!(fs::read(root.join("a"))?, before);
            repo.apply_patches(&parse(&patch, 1, false)?, ApplyTarget::Both, false)?;
            git(root, &["commit", "-qm", "resource"])?;
        }
    }
    Ok(())
}

#[test]
fn nul_in_function_context_is_source_data_but_not_in_ranges_or_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        let path = root.join("art.ai");
        let old = format!("{}\nHeading\0suffix\n.\n.\n.\nold\0\n", "x".repeat(8000));
        let new = old.replace("old", "new");
        fs::write(&path, &old)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "art"])?;
        fs::write(&path, &new)?;
        let patch = git(root, &["diff", "--binary", "--full-index"])?.stdout;
        let heading = b"@@ Heading\0suffix";
        assert!(patch.windows(heading.len()).any(|w| w == heading));
        git(root, &["reset", "--hard", "-q"])?;
        let repo = Repository::discover(root)?;
        for (reverse, expected) in [(false, &new), (true, &old)] {
            let mut input = ApplyInput::default();
            input.read(patch.as_slice(), 1, reverse, ParseOptions::default())?;
            repo.apply_patches(&input.finish(), ApplyTarget::Both, false)?;
            assert_eq!(fs::read(&path)?, expected.as_bytes());
            assert_eq!(git(root, &["show", ":art.ai"])?.stdout, expected.as_bytes());
        }
        for prefix in [b"+++ b/".as_slice(), b"@@ -", b" @@"] {
            let mut bad = patch.clone();
            let at = bad
                .windows(prefix.len())
                .position(|w| w == prefix)
                .ok_or("missing prefix")?;
            bad[at + prefix.len()] = 0;
            assert!(parse(&bad, 1, false).is_err());
        }
    }
    Ok(())
}
