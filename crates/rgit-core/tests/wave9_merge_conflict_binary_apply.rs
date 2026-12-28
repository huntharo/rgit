//! Offline checks of the parser, preflight and bounded merge escape path.
use crate::common::{Result, git, git_command};
use rgit_core::{
    Repository,
    patch_exchange::{ApplyInput, ParseOptions, parse},
    write::ApplyTarget,
};
use std::{
    fs,
    io::{self, BufReader, Read},
    path::Path,
};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn corrupt_binary_in_either_direction_aborts_the_whole_plan() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        let before = b"\0old binary\xff";
        fs::write(root.join("a"), b"original\n")?;
        fs::write(root.join("z"), before)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "before"])?;
        fs::write(root.join("a"), b"updated\n")?;
        fs::write(root.join("z"), b"\0new binary\x80")?;
        let patch = git(root, &["diff", "--binary", "--full-index"])?.stdout;
        git(root, &["reset", "--hard", "-q"])?;
        let repo = Repository::discover(root)?;
        let index = fs::read(root.join(".git/index"))?;
        let locate = |s: &[u8]| {
            patch
                .windows(s.len())
                .rposition(|w| w == s)
                .ok_or("missing header")
        };
        let old = locate(b"index ")? + 6;
        let new = old + if hash == "sha1" { 42 } else { 66 };
        let literal = b"literal ";
        let mut broken = vec![];
        for pos in [old, new] {
            let mut bad = patch.clone();
            bad[pos] = if bad[pos] == b'0' { b'1' } else { b'0' };
            broken.push(bad);
        }
        let mut count = 0;
        for (pos, _) in patch
            .windows(literal.len())
            .enumerate()
            .filter(|(_, v)| *v == literal)
        {
            count += 1;
            let start = pos
                + patch[pos..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .ok_or("no payload")?
                + 1;
            let end = start
                + patch[start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .ok_or("short literal")?;
            // Framing, alphabet, zlib header and checksum. The last two
            // retain a valid length and alphabet.
            for (at, byte) in [
                (start, b'0'),
                (start + 1, b':'),
                (start + 1, b'0'),
                (end - 5, b'0'),
            ] {
                let mut bad = patch.clone();
                bad[at] = if bad[at] == byte { b'1' } else { byte };
                broken.push(bad);
            }
        }
        assert_eq!(count, 2);
        for bad in broken {
            for target in [ApplyTarget::Worktree, ApplyTarget::Both, ApplyTarget::Index] {
                let result =
                    parse(&bad, 1, false).and_then(|p| repo.apply_patches(&p, target, false));
                assert!(result.is_err());
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(fs::read(root.join("a"))?, b"original\n");
                assert_eq!(fs::read(root.join("z"))?, before);
                assert!(!root.join(".git/rgit-apply").exists());
                assert!(!root.join(".git/index.lock").exists());
            }
        }
    }
    Ok(())
}

#[test]
fn streamed_series_crosses_the_old_cumulative_limit_in_reverse_order() -> Result {
    // Generate cover text on demand. The first file header straddles a
    // batch boundary and only small mode records need to survive.
    let mut reader: Box<dyn Read> = Box::new(io::empty());
    for n in 0..33 {
        let file = if n == 0 { "first" } else { "last" };
        let header = format!("\ndiff --git a/{file} b/{file}\nold mode 100644\nnew mode 100755\n");
        reader = Box::new(
            reader
                .chain(io::repeat(b'x').take(8 * 1024 * 1024 - 4))
                .chain(io::Cursor::new(header)),
        );
    }
    let mut input = ApplyInput::default();
    input.read(BufReader::new(reader), 1, true, ParseOptions::default())?;
    let files = input.finish();
    assert_eq!(files.len(), 33);
    assert_eq!(files[0].old.as_deref(), Some(b"last".as_slice()));
    assert_eq!(files[32].old.as_deref(), Some(b"first".as_slice()));
    assert_eq!(files[32].new_mode, Some(0o100644));
    Ok(())
}

#[test]
fn dense_disjoint_and_overlapping_edits_outlive_the_kernel_budget() -> Result {
    // Repeated small changes separated by unique lines force successively
    // smaller histogram scans. Prove that this exercises the actual limit.
    use rgit_kernel::merge::{MergeError, merge_blob};
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        let text = |prefix: &str, end: &str| {
            let mut data = String::new();
            for i in 0..3200 {
                data.push_str(&format!("{prefix}-{i}\nshared-{i}\n"));
            }
            data.push_str(end);
            data
        };
        let base = text("base", "unchanged\nend\n");
        let left = text("left", "unchanged\nend\n");
        for (name, contents) in [("main", &base), ("left", &left)] {
            if name == "left" {
                git(root, &["switch", "-qc", name])?;
            }
            fs::write(root.join("f"), contents)?;
            git(root, &["add", "f"])?;
            git(root, &["commit", "-qm", name])?;
        }
        for (name, prefix, conflict) in [("clean", "base", false), ("overlap", "right", true)] {
            let right = text(prefix, "unchanged\nnew end\n");
            assert_eq!(
                merge_blob(
                    base.as_bytes(),
                    left.as_bytes(),
                    right.as_bytes(),
                    b"L",
                    b"R"
                ),
                Err(MergeError::LineWorkLimit)
            );
            git(root, &["switch", "-qc", name, "main"])?;
            fs::write(root.join("f"), right)?;
            git(root, &["commit", "-qam", name])?;
            let args = ["merge-tree", "--write-tree", "--no-messages", "left", name];
            let oracle = git_command(root).args(args).output()?;
            assert_eq!(oracle.status.code(), Some(i32::from(conflict)));
            let got = Repository::discover(root)?.merge_tree(
                rgit_core::BStr::new(b"left"),
                rgit_core::BStr::new(name.as_bytes()),
                None,
            )?;
            assert_eq!(!got.conflicts.is_empty(), conflict);
            assert_eq!(
                got.id.to_string().as_bytes(),
                oracle
                    .stdout
                    .split(|&b| b == b'\n')
                    .next()
                    .ok_or("missing tree")?
            );
        }
    }
    Ok(())
}
