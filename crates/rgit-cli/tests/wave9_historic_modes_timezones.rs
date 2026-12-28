//! Historical objects must remain readable without hiding fsck diagnostics.
use crate::support::{Result, git, git_command, in_process, rgit, same};
use std::{fs, io::Write, path::Path, process::Command};

fn write_object(root: &Path, kind: &str, data: &[u8]) -> Result<String> {
    fs::write(root.join(".git/raw"), data)?;
    let out = git(
        root,
        &["hash-object", "-w", "--literally", "-t", kind, ".git/raw"],
    )?;
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

fn row(bytes: &mut Vec<u8>, mode: &str, path: &str, id: &str) -> Result {
    write!(bytes, "{mode} {path}\0")?;
    for pair in id.as_bytes().as_chunks::<2>().0 {
        bytes.push(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
    }
    Ok(())
}

fn compare_fsck(root: &Path, args: &[&str], status: i32) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(expected.status.code(), Some(status), "{expected:?}");
    assert_eq!(actual.status.code(), Some(status), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    Ok(())
}

// Compare identities after C Git has checked the complete streams. Pack
// ordering and compression are independent of the stored object bytes.
fn pack_ids(root: &Path, name: &str, data: &[u8]) -> Result<Vec<String>> {
    let path = format!("{name}.pack");
    fs::write(root.join(&path), data)?;
    git(root, &["index-pack", &path])?;
    let out = git(root, &["verify-pack", "-v", &format!("{name}.idx")])?;
    let count = u32::from_be_bytes(data[8..12].try_into()?) as usize;
    let mut ids = std::str::from_utf8(&out.stdout)?
        .lines()
        .take(count)
        .filter_map(|line| line.split_once(' ').map(|(id, _)| id.to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), count);
    ids.sort_unstable();
    Ok(ids)
}

#[test]
fn historic_tree_walks_and_packs_keep_the_original_objects() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                backend,
            ],
        )?;
        git(root, &["commit", "--allow-empty", "-qm", "base"])?;
        let blob = write_object(root, "blob", b"historic\n")?;
        let mut sub = Vec::new();
        for (i, mode) in [
            "100664", "100660", "100640", "100600", "100775", "100750", "0100644", "104755",
        ]
        .iter()
        .enumerate()
        {
            row(&mut sub, mode, &format!("f{i}"), &blob)?;
        }
        let subtree = write_object(root, "tree", &sub)?;
        let mut top = Vec::new();
        row(&mut top, "040000", "dir", &subtree)?;
        let tree = write_object(root, "tree", &top)?;
        let commit = git(
            root,
            &["commit-tree", &tree, "-p", "HEAD", "-m", "historic"],
        )?;
        git(
            root,
            &[
                "update-ref",
                "refs/heads/topic",
                std::str::from_utf8(&commit.stdout)?.trim(),
            ],
        )?;

        for args in [
            &["ls-tree", "topic"][..],
            &["ls-tree", "-r", "topic"],
            &["rev-list", "--objects", "topic"],
            &["blame", "--porcelain", "topic", "--", "dir/f6"],
            &["diff", "main", "topic"],
            &["log", "--oneline", "topic", "--", "dir/f6"],
        ] {
            same(root, args)?;
        }
        compare_fsck(root, &["fsck"], 0)?;
        compare_fsck(root, &["fsck", "--strict"], 1)?;
        compare_fsck(root, &["fsck", "--connectivity-only"], 0)?;

        // Verify the pack independently, including the IDs of the raw trees.
        let args = ["pack-objects", "--revs", "--stdout"];
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command.current_dir(root).args(args);
        let pack = in_process(&command, b"topic\n")?;
        assert!(
            pack.status.success(),
            "{}",
            String::from_utf8_lossy(&pack.stderr)
        );
        // Both refs are reachable from topic.
        let oracle = git(root, &["pack-objects", "--revs", "--stdout", "--all"])?;
        let ids = pack_ids(root, "out", &pack.stdout)?;
        assert_eq!(ids, pack_ids(root, "oracle", &oracle.stdout)?);
        assert!(ids.contains(&tree) && ids.contains(&subtree) && ids.contains(&blob));

        git(root, &["checkout", "-q", "topic"])?;
        let index = git(root, &["ls-files", "--stage"])?;
        git(root, &["checkout", "-q", "main"])?;
        let output = rgit(root, &["checkout", "topic"])?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(git(root, &["ls-files", "--stage"])?.stdout, index.stdout);
        assert_eq!(fs::read(root.join("dir/f6"))?, b"historic\n");
        git(root, &["repack", "-adq"])?;
        same(root, &["blame", "--porcelain", "HEAD", "--", "dir/f0"])?;
        compare_fsck(root, &["fsck", "--full"], 0)?;
    }
    Ok(())
}
