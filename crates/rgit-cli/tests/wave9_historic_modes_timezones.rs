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

fn timezone_fixture(hash: &str, author: &str, committer: &str) -> Result<tempfile::TempDir> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    let tree = write_object(root, "tree", b"")?;
    let raw = format!(
        "tree {tree}\nauthor A <a@b.c> 1312735823{author}\ncommitter B <b@c.d> 1312735824{committer}\n\nhistoric\n"
    );
    let id = write_object(root, "commit", raw.as_bytes())?;
    git(root, &["update-ref", "HEAD", &id])?;
    Ok(temp)
}

#[test]
fn rails_offset_survives_history_and_cross_implementation_commit_graphs() -> Result {
    // Both identities in rails/rails 4cf94979 have +051800. Use different
    // timestamps here so reading the author date into the graph would fail.
    for hash in ["sha1", "sha256"] {
        let fixture = timezone_fixture(hash, " +051800", " +051800")?;
        let root = fixture.path();
        for args in [
            &["rev-list", "--all", "--count"][..],
            &["log"],
            &["log", "--format=%at %ct %an %cn %ad %cd %ai %ci %aI %cI %s"],
            &["log", "--date=raw"],
            &["show", "-s", "--pretty=fuller", "HEAD"],
            &["show", "-s", "--pretty=raw", "HEAD"],
        ] {
            same(root, args)?;
        }
        compare_fsck(root, &["fsck"], 1)?;
        compare_fsck(root, &["fsck", "--full"], 1)?;
        compare_fsck(root, &["fsck", "--strict"], 1)?;
        compare_fsck(root, &["fsck", "--connectivity-only"], 0)?;
        compare_fsck(root, &["-c", "fsck.badTimezone=warn", "fsck"], 0)?;
        compare_fsck(root, &["-c", "fsck.badTimezone=bad", "fsck"], 128)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        same(root, &["commit-graph", "verify"])?;
        same(root, &["rev-list", "--all", "--count"])?;
        fs::remove_file(root.join(".git/objects/info/commit-graph"))?;
        let output = rgit(root, &["commit-graph", "write", "--reachable"])?;
        assert!(output.status.success(), "{output:?}");
        same(root, &["commit-graph", "verify"])?;
        git(root, &["repack", "-adq"])?;
        compare_fsck(root, &["fsck", "--full"], 1)?;
        for (severity, status) in [("warn", 0), ("ignore", 0), ("error", 1)] {
            git(root, &["config", "fsck.badTimezone", severity])?;
            compare_fsck(root, &["fsck", "--full"], status)?;
        }
    }
    Ok(())
}

#[test]
fn timezone_shape_is_checked_even_without_strict_or_a_graph() -> Result {
    for hash in ["sha1", "sha256"] {
        for (author, committer, status) in [
            (" +05300", " +0000", 1),
            (" +0000", " -00000", 1),
            (" +9999", " -0000", 0),
            (" +01:30", " -053", 1),
            (" +123456789", " +12345678901234", 1),
            (" +0200junk", " +0000", 1),
            (" +0000", " +", 1),
            (" +0000", " UTC", 1),
            (" foo+0000", " +0000", 1),
            ("", " +0000", 1),
            (" +0000", "", 1),
        ] {
            let fixture = timezone_fixture(hash, author, committer)?;
            let root = fixture.path();
            same(root, &["rev-list", "--all", "--count"])?;
            same(root, &["rev-list", "--timestamp", "--all"])?;
            same(root, &["log", "--pretty=fuller"])?;
            compare_fsck(root, &["fsck", "--full"], status)?;
            same(
                root,
                &["log", "--format=%at|%ct|%ai|%aI|%ci|%cI|%ad|%cd|%as|%cs"],
            )?;
        }
    }
    Ok(())
}

#[test]
fn packed_historic_modes_and_oversized_zone_survive_export() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let blob = write_object(root, "blob", b"historic\n")?;
        let mut entries = Vec::new();
        row(&mut entries, "100664", "file", &blob)?;
        let child = write_object(root, "tree", &entries)?;
        entries.clear();
        row(&mut entries, "040000", "dir", &child)?;
        let tree = write_object(root, "tree", &entries)?;
        let who = "A <a@example.org> 1312735823 +051800";
        let raw = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\nlegacy\n");
        let tip = write_object(root, "commit", raw.as_bytes())?;
        git(root, &["update-ref", "HEAD", &tip])?;
        git(root, &["repack", "-adq"])?;
        same(root, &["rev-list", "--objects", "HEAD"])?;
        same(root, &["log", "--format=%at %ct %ai %cI"])?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .args(["pack-objects", "--revs", "--stdout"]);
        let pack = in_process(&cmd, b"HEAD\nHEAD\n")?;
        assert!(pack.status.success(), "{pack:?}");
        let mut expected = vec![blob, child, tree, tip];
        expected.sort_unstable();
        assert_eq!(pack_ids(root, "local", &pack.stdout)?, expected);
        same(root, &["verify-pack", "-v", "local.idx"])?;
        for format in ["--format=tar", "--format=zip"] {
            let args = ["archive", format, "HEAD"];
            let oracle = git_command(root).env("TZ", "UTC").args(args).output()?;
            assert!(oracle.status.success(), "{oracle:?}");
            let actual = rgit(root, &args)?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, oracle.stdout, "{hash} {format}");
        }
    }
    Ok(())
}

#[test]
fn restored_trees_and_reflog_selectors_match_git_in_both_walks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = crate::support::fixture(hash)?;
        let root = dir.path();
        let path = root.join("file.txt");
        let original = fs::read(&path)?;
        for (msg, data) in [("changed", b"other".as_slice()), ("restored", &original)] {
            fs::write(&path, data)?;
            git(root, &["commit", "-qam", msg])?;
        }
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-adq"])?;
            }
            for rev in [
                "HEAD~1..HEAD",
                "HEAD@{1}",
                "HEAD@{1}..HEAD",
                "HEAD^{/changed}",
            ] {
                let list = git(root, &["rev-list", "--objects", "--no-object-names", rev])?;
                let mut expected = std::str::from_utf8(&list.stdout)?
                    .lines()
                    .collect::<Vec<_>>();
                expected.sort_unstable();
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
                cmd.current_dir(root).args([
                    "pack-objects",
                    "--revs",
                    "--no-use-bitmap-index",
                    "--stdout",
                ]);
                let output = in_process(&cmd, format!("{rev}\n").as_bytes())?;
                assert!(output.status.success(), "{rev}: {output:?}");
                assert_eq!(
                    pack_ids(root, "result", &output.stdout)?,
                    expected,
                    "{packed} {rev}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn strict_receivers_reject_historic_zones_before_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = timezone_fixture(hash, " +051800", " +0000")?;
        let pack = git(dir.path(), &["pack-objects", "--revs", "--all", "--stdout"])?;
        for args in [
            &["index-pack", "--strict", "--stdin"][..],
            &["unpack-objects", "--strict"],
        ] {
            let receiver = tempfile::tempdir()?;
            let root = receiver.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(root).args(args);
            let output = in_process(&cmd, &pack.stdout)?;
            assert_eq!(output.status.code(), Some(128), "{args:?} {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("badTimezone"),
                "{output:?}"
            );
            assert!(
                git(root, &["count-objects", "-v"])?
                    .stdout
                    .starts_with(b"count: 0\n")
            );
            assert!(
                fs::read_dir(root.join(".git/objects/pack"))?
                    .next()
                    .is_none()
            );
        }
    }
    Ok(())
}

#[test]
fn raw_date_diagnostics_and_archive_substitutions_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for date in [
            "1312735823 +051800",
            "1312735823 foo+0000",
            "1312735823",
            " 1111111111 +0",
            "-2 +0000",
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            fs::write(root.join(".gitattributes"), b"f export-subst\n")?;
            fs::write(root.join("f"), b"$Format:%at|%ai|%aI|%as|%ad|%cI$\n")?;
            git(root, &["add", "."])?;
            let tree = String::from_utf8(git(root, &["write-tree"])?.stdout)?;
            let raw = format!(
                "tree {tree}author A <a@b.c> {date}\ncommitter B <b@c.d> 1312735824 +051800\n\nhistoric\n"
            );
            let id = write_object(root, "commit", raw.as_bytes())?;
            git(root, &["update-ref", "HEAD", &id])?;
            compare_fsck(root, &["fsck", "--full"], 1)?;
            if date.starts_with("1312735823") {
                same(root, &["archive", "HEAD"])?;
            }
        }
    }
    Ok(())
}
