//! PWR-709. Independent fixtures identified by clean-room catalog metadata.
//! Git decodes both repositories after writes, including failed operations.
use crate::{
    odb_pack_gc_p0_matrix::{
        HASHES, PACK, commit, compare, inspect, native, packs, reference, repo,
    },
    support::{Result, git, git_command},
    wave6_support::{Driver, run, success},
};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

struct Pair(TempDir, TempDir);

impl Pair {
    fn new(hash: &str) -> Result<Self> {
        let pair = Self(tempdir()?, tempdir()?);
        pair.seed(&["init", "-qb", "main", "--object-format", hash])?;
        pair.seed(&["config", "core.autocrlf", "false"])?;
        pair.seed(&["config", "gc.auto", "0"])?;
        pair.write("src/a", b"one\n")?;
        pair.write("src/b", b"two\n")?;
        pair.write("src2", b"neighbor\n")?;
        pair.seed(&["add", "."])?;
        pair.seed(&["commit", "-qm", "first"])?;
        Ok(pair)
    }
    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }
    fn seed(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }
    fn write(&self, name: &str, data: &[u8]) -> Result {
        for root in self.roots() {
            let path = root.join(name);
            fs::create_dir_all(path.parent().ok_or("parent")?)?;
            fs::write(path, data)?;
        }
        Ok(())
    }
    fn check(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.input(args, b"", 0)
    }
    fn input(&self, args: &[&str], data: &[u8], code: i32) -> Result<Vec<u8>> {
        let [left, right] = self.roots();
        let want = run(Driver::Git, left, args, data)?;
        let got = run(Driver::Rgit, right, args, data)?;
        assert_eq!(want.status.code(), Some(code), "git {args:?}: {want:?}");
        assert_eq!(got.status.code(), Some(code), "rgit {args:?}: {got:?}");
        assert_eq!(got.stdout, want.stdout, "{args:?}");
        Ok(got.stdout)
    }
    fn state(&self) -> Result {
        let [left, right] = self.roots();
        for args in [
            &["ls-files", "-svz"][..],
            &["status", "--porcelain=v1", "-z"],
            &["rev-parse", "HEAD"],
        ] {
            assert_eq!(
                git(right, args)?.stdout,
                git(left, args)?.stdout,
                "{args:?}"
            );
        }
        Ok(())
    }
}

// upstream=t1005
#[test]
fn reset_unmerged_and_discard_local_edits() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        p.write("src/a", b"next\n")?;
        p.seed(&["commit", "-qam", "next"])?;
        p.seed(&["read-tree", "-m", "HEAD^", "HEAD", "HEAD^:src"])?;
        assert!(!git(p.0.path(), &["ls-files", "-u"])?.stdout.is_empty());
        for stage in [":1:src/a", ":2:src/a"] {
            p.check(&["cat-file", "blob", stage])?;
        }
        p.write("src/a", b"local\n")?;
        p.check(&["read-tree", "--reset", "-u", "HEAD"])?;
        p.state()?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("src/a"))?, b"next\n");
        }
    }
    Ok(())
}

// upstream=t1020
#[test]
fn nested_index_operands_and_relative_listing() -> Result {
    let p = Pair::new("sha256")?;
    p.write("src/a", b"changed\n")?;
    p.write("src2", b"outside\n")?;
    p.check(&["-C", "src", "update-index", "a", "../src2"])?;
    for flag in ["-s", "--full-name", "-z"] {
        p.check(&["-C", "src", "ls-files", flag, "--", ".", "../src2"])?;
    }
    p.state()
}

// upstream=t1051
#[test]
fn large_text_conversion_round_trip() -> Result {
    let p = Pair::new("sha1")?;
    p.seed(&["config", "core.bigFileThreshold", "1024"])?;
    p.write(".gitattributes", b"*.txt text eol=lf\n")?;
    p.write("large.txt", &b"line with ending\r\n".repeat(65536))?;
    p.check(&["update-index", "--add", "large.txt"])?;
    let data = p.check(&["cat-file", "blob", ":large.txt"])?;
    assert_eq!(data, b"line with ending\n".repeat(65536));
    p.check(&["ls-files", "--eol", "large.txt"])?;
    p.state()
}

// upstream=t2101
#[test]
fn reupdate_only_staged_paths_in_split_index() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        p.seed(&["update-index", "--split-index"])?;
        p.write("src/a", b"staged")?;
        p.write("src/new", b"added")?;
        p.seed(&["add", "src"])?;
        p.write("src/a", b"edited again")?;
        p.write("src/b", b"unstaged")?;
        p.write("src/new", b"second edit")?;
        p.check(&["update-index", "--again", "src/a"])?;
        p.state()?;
        p.check(&["update-index", "-g"])?;
        p.state()?;
        p.check(&["update-index", "--no-split-index"])?;
        p.state()?;
    }
    Ok(())
}

// upstream=t2104
#[test]
fn explicit_remove_drops_skipped_entry_in_split_index() -> Result {
    let p = Pair::new("sha1")?;
    p.check(&["update-index", "--skip-worktree", "src/b"])?;
    for root in p.roots() {
        fs::remove_file(root.join("src/b"))?;
    }
    p.check(&["update-index", "--split-index"])?;
    assert_eq!(p.check(&["ls-files", "-v", "src/b"])?, b"S src/b\n");
    p.check(&["update-index", "--remove", "src/b"])?;
    assert!(p.check(&["ls-files", "-v", "src/b"])?.is_empty());
    p.state()
}

// upstream=t3000
#[test]
fn other_directories_respect_exclusions() -> Result {
    let p = Pair::new("sha1")?;
    p.write(".git/info/exclude", b"*.tmp\n")?;
    p.write("src/kept", b"x")?;
    p.write("nested/here", b"x")?;
    p.write("hidden/ignored.tmp", b"x")?;
    p.write("src/drop.tmp", b"x")?;
    p.check(&["ls-files", "-oz", "--exclude-standard"])?;
    p.check(&["ls-files", "-oi", "--exclude-standard"])?;
    p.check(&[
        "ls-files",
        "-o",
        "--directory",
        "--no-empty-directory",
        "--exclude-standard",
    ])?;
    Ok(())
}

// upstream=t3010
#[test]
fn killed_file_and_directory_obstructions() -> Result {
    let p = Pair::new("sha1")?;
    for root in p.roots() {
        fs::remove_file(root.join("src2"))?;
        fs::remove_dir_all(root.join("src"))?;
    }
    p.write("src2/child", b"obstruction")?;
    p.write("src", b"other")?;
    for flags in ["-kt", "-mt", "-dt", "-tmdk", "-kmz"] {
        assert!(!p.check(&["ls-files", flags])?.is_empty());
    }
    Ok(())
}

// upstream=t3100
#[test]
fn restricted_tree_walk_uses_component_boundaries() -> Result {
    let p = Pair::new("sha256")?;
    for path in ["src", "src/", "src/b", "src2", "absent"] {
        p.check(&["ls-tree", "-rt", "HEAD", "--", path])?;
        p.check(&["ls-tree", "-d", "HEAD", "--", path])?;
    }
    p.check(&["ls-tree", "-rz", "HEAD", "--", "src/a", "src2"])?;
    Ok(())
}

// upstream=t3101
#[test]
fn tree_from_subdirectory_distinguishes_full_name_and_full_tree() -> Result {
    let p = Pair::new("sha1")?;
    for flag in ["-r", "--full-name", "--full-tree"] {
        p.check(&["-C", "src", "ls-tree", flag, "HEAD"])?;
    }
    p.check(&["-C", "src", "ls-tree", "HEAD", "--", ".", "../src2"])?;
    Ok(())
}

// upstream=t3105
#[test]
fn formatted_tree_and_unsorted_mktree_round_trip() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        for flag in [
            "--object-only",
            "--name-status",
            "-l",
            "--format=%(objectmode) %(objecttype) %(objectname)%x09%(path)",
        ] {
            p.check(&["ls-tree", "-rtz", flag, "HEAD"])?;
        }
        let entries = p.check(&["ls-tree", "HEAD"])?;
        let mut reversed = Vec::new();
        for entry in entries.split_inclusive(|b| *b == b'\n').rev() {
            reversed.extend_from_slice(entry);
        }
        let tree = p.input(&["mktree"], &reversed, 0)?;
        assert_eq!(tree, git(p.0.path(), &["rev-parse", "HEAD^{tree}"])?.stdout);
    }
    Ok(())
}

// upstream=t2002
#[test]
fn checkout_index_updates_only_requested_files() -> Result {
    let p = Pair::new("sha1")?;
    p.write("src/a", b"dirty")?;
    for root in p.roots() {
        fs::remove_file(root.join("src/b"))?;
    }
    p.check(&["checkout-index", "-fu", "src/a"])?;
    p.state()?;
    p.input(&["checkout-index", "-u", "-z", "--stdin"], b"src/b\0", 0)?;
    p.state()
}

// upstream=t2019
#[test]
fn branch_beats_path_until_explicit_separator() -> Result {
    let p = Pair::new("sha256")?;
    p.seed(&["branch", "src2"])?;
    p.write("src2", b"dirty")?;
    p.check(&["checkout", "src2"])?;
    assert_eq!(p.check(&["symbolic-ref", "HEAD"])?, b"refs/heads/src2\n");
    p.state()?;
    p.check(&["checkout", "--", "src2"])?;
    p.write("src/a", b"carry on switch")?;
    p.check(&["switch", "main"])?;
    p.check(&["symbolic-ref", "HEAD"])?;
    p.state()
}

// upstream=t2070
#[test]
fn restore_staged_and_worktree_have_distinct_sources() -> Result {
    let p = Pair::new("sha1")?;
    p.write("src/a", b"staged")?;
    p.seed(&["add", "src/a"])?;
    p.write("src/a", b"worktree")?;
    p.check(&["restore", "src/a"])?;
    p.state()?;
    p.check(&["restore", "--staged", "src/a"])?;
    p.state()?;
    p.check(&[
        "restore",
        "--staged",
        "--worktree",
        "--source=HEAD",
        "--",
        "src",
    ])?;
    p.state()
}

// upstream=t1100
#[test]
fn commit_tree_duplicate_parent_and_paragraphs() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        let args = [
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "title",
            "-p",
            "main",
            "-m",
            "details",
        ];
        let want = run(Driver::Git, p.0.path(), &args, b"")?;
        let got = run(Driver::Rgit, p.1.path(), &args, b"")?;
        assert!(want.status.success() && got.status.success());
        assert_eq!(got.stdout, want.stdout);
        assert_eq!(got.stderr, want.stderr);
        let id = std::str::from_utf8(&got.stdout)?.trim();
        assert!(
            p.check(&["cat-file", "commit", id])?
                .ends_with(b"\ntitle\n\ndetails\n")
        );
    }
    Ok(())
}

// upstream=t2404
#[test]
fn linked_config_shadows_common_only_in_its_worktree() -> Result {
    let p = Pair::new("sha1")?;
    p.seed(&["config", "extensions.worktreeConfig", "true"])?;
    p.seed(&["config", "demo.color", "blue"])?;
    p.seed(&["worktree", "add", "-q", "--detach", "linked"])?;
    p.seed(&["-C", "linked", "config", "--worktree", "demo.color", "red"])?;
    assert_eq!(
        p.check(&["-C", "linked", "config", "--get", "demo.color"])?,
        b"red\n"
    );
    assert_eq!(p.check(&["config", "--get", "demo.color"])?, b"blue\n");
    Ok(())
}

// upstream=t6133
#[test]
fn ambiguous_revision_and_filename_require_separator() -> Result {
    let p = Pair::new("sha1")?;
    p.seed(&["branch", "src2"])?;
    for cmd in ["log", "rev-list"] {
        p.input(&[cmd, "HEAD", "src2"], b"", 128)?;
        p.check(&[cmd, "src2", "--"])?;
        p.check(&[cmd, "HEAD", "--", "src2"])?;
        p.check(&[cmd, "HEAD", "src/a"])?;
    }
    Ok(())
}

// upstream=t5305
#[test]
fn include_only_tags_whose_targets_are_packed() -> Result {
    for hash in HASHES {
        let d = repo(hash, "files")?;
        let root = d.path();
        git(root, &["tag", "-am", "old", "old"])?;
        git(root, &["tag", "-am", "chain", "nested", "old"])?;
        commit(root, 2)?;
        git(root, &["tag", "-am", "new", "new"])?;
        let args = ["pack-objects", "--stdout", "--revs", "--include-tag"];
        let input = b"HEAD^\n";
        let want = inspect(root, &success(Driver::Git, root, &args, input)?)?;
        assert!(want.contains(&reference(root, &["rev-parse", "nested"])?));
        assert!(!want.contains(&reference(root, &["rev-parse", "new"])?));
        assert_eq!(
            inspect(root, &success(Driver::Rgit, root, &args, input)?)?,
            want
        );
    }
    Ok(())
}

// upstream=t5320
#[test]
fn island_pack_preserves_disjoint_histories() -> Result {
    for hash in HASHES {
        let d = repo(hash, "files")?;
        let root = d.path();
        git(root, &["checkout", "--orphan", "second"])?;
        commit(root, 2)?;
        git(root, &["config", "pack.island", "^refs/heads/(.*)$"])?;
        git(root, &["repack", "-ad"])?;
        let args = [
            "pack-objects",
            "--stdout",
            "--all",
            "--delta-islands",
            "--delta-base-offset",
        ];
        assert!(compare(root, &args, b"")? > 6);
    }
    Ok(())
}

// upstream=t5323
#[test]
fn repack_removes_redundant_subset_pack() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        p.seed(&["repack", "-ad"])?;
        p.write("src/a", b"next")?;
        p.seed(&["commit", "-qam", "second"])?;
        p.seed(&["repack", "-a"])?;
        for root in p.roots() {
            assert_eq!(packs(root, "pack")?.len(), 2);
            let redundant = git_command(root)
                .args(["pack-redundant", "--i-still-use-this", "--all"])
                .output()?;
            if !redundant.status.success() {
                let message = String::from_utf8_lossy(&redundant.stderr);
                assert!(
                    message.contains("not a git command") || message.contains("unknown option"),
                    "{message}"
                );
                eprintln!(
                    "Git lacks the legacy pack-redundant invocation. Comparing repack and fsck directly."
                );
            } else {
                assert_eq!(
                    redundant
                        .stdout
                        .split(|&b| b == b'\n')
                        .filter(|l| !l.is_empty())
                        .count(),
                    2
                );
            }
        }
        p.check(&["repack", "-adq"])?;
        for root in p.roots() {
            assert_eq!(packs(root, "pack")?.len(), 1);
            git(root, &["fsck", "--strict"])?;
        }
        p.check(&["cat-file", "--batch-check", "--batch-all-objects"])?;
    }
    Ok(())
}

// upstream=t5332
#[test]
fn multi_pack_bitmap_stream_reindexes_in_empty_store() -> Result {
    for hash in HASHES {
        let d = repo(hash, "files")?;
        let root = d.path();
        git(root, &["repack", "-d"])?;
        commit(root, 2)?;
        git(root, &["repack", "-d"])?;
        assert_eq!(packs(root, "pack")?.len(), 2);
        native(root, &["multi-pack-index", "write", "--bitmap"])?;
        git(root, &["multi-pack-index", "verify"])?;
        let args = ["pack-objects", "--stdout", "--revs", "--use-bitmap-index"];
        let want = inspect(root, &success(Driver::Git, root, &args, b"HEAD\n")?)?;
        let stream = success(Driver::Rgit, root, &args, b"HEAD\n")?;
        assert_eq!(inspect(root, &stream)?, want);
        let dest = tempdir()?;
        git(dest.path(), &["init", "-q", "--object-format", hash])?;
        success(
            Driver::Rgit,
            dest.path(),
            &["index-pack", "--stdin", "--strict"],
            &stream,
        )?;
        let list = ["cat-file", "--batch-all-objects", "--batch-check"];
        assert_eq!(git(dest.path(), &list)?.stdout, git(root, &list)?.stdout);
    }
    Ok(())
}

// upstream=t5334
#[test]
fn incremental_midx_reads_across_layers() -> Result {
    for hash in HASHES {
        let d = repo(hash, "files")?;
        let root = d.path();
        let help = git_command(root)
            .args(["multi-pack-index", "write", "-h"])
            .output()?;
        if !String::from_utf8_lossy(&help.stdout).contains("incremental")
            && !String::from_utf8_lossy(&help.stderr).contains("incremental")
        {
            eprintln!("SKIP layer fixture: Git lacks multi-pack-index write --incremental");
            return Ok(());
        }
        for step in 1..=3 {
            if step > 1 {
                commit(root, step)?;
            }
            git(root, &["repack", "-d"])?;
            git(root, &["multi-pack-index", "write", "--incremental"])?;
        }
        let chain = fs::read_to_string(
            root.join(PACK)
                .join("multi-pack-index.d/multi-pack-index-chain"),
        )?;
        assert_eq!(chain.lines().count(), 3);
        for args in [
            &["multi-pack-index", "verify"][..],
            &["cat-file", "--batch-check", "--batch-all-objects"],
            &["rev-list", "--objects", "--count", "HEAD"],
            &["cat-file", "blob", "HEAD:dir/data"],
            &["cat-file", "blob", "HEAD~2:dir/data"],
        ] {
            assert_eq!(native(root, args)?, git(root, args)?.stdout);
        }
        // A valid layer in the wrong slot must not be trusted, even if
        // every physical .idx is available for an ordinary object lookup.
        let mut layers = chain.lines();
        let first = layers.next().ok_or("first layer")?;
        let second = layers.next().ok_or("second layer")?;
        let layer = |id: &str| {
            root.join(PACK)
                .join(format!("multi-pack-index.d/multi-pack-index-{id}.midx"))
        };
        fs::remove_file(layer(second))?;
        fs::copy(layer(first), layer(second))?;
        let out = run(Driver::Rgit, root, &["multi-pack-index", "verify"], b"")?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("multi-pack-index chain"));
    }
    Ok(())
}

// upstream=t5544
#[test]
fn upload_hook_configuration_does_not_intercept_local_pack_objects() -> Result {
    let d = repo("sha256", "files")?;
    let root = d.path();
    git(
        root,
        &[
            "config",
            "uploadpack.packObjectsHook",
            "nonexistent-test-program",
        ],
    )?;
    assert!(compare(root, &["pack-objects", "--stdout", "--revs"], b"HEAD\n")? > 0);
    Ok(())
}

// upstream=t7701
#[test]
fn unpack_unreachable_payload_before_repack() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        let d = repo(hash, "files")?;
        let root = d.path();
        let id = reference(root, &["rev-parse", "HEAD:tiny"])?;
        let pack = success(
            Driver::Git,
            root,
            &["pack-objects", "--stdout"],
            format!("{id}\n").as_bytes(),
        )?;
        p.input(&["unpack-objects", "-n", "-q"], &pack, 0)?;
        p.input(&["cat-file", "-e", &id], b"", 1)?;
        p.input(&["unpack-objects", "-q", "--strict"], &pack, 0)?;
        p.check(&["repack", "-q", "-d"])?;
        assert_eq!(p.check(&["cat-file", "blob", &id])?, b"abc");
        p.check(&["fsck", "--unreachable"])?;
    }
    Ok(())
}

// upstream=t6501
#[test]
fn fresh_unreachable_blob_survives_gc_and_graph_update() -> Result {
    for hash in HASHES {
        let p = Pair::new(hash)?;
        let data = b"pending work";
        let output = p.input(&["hash-object", "-w", "--stdin"], data, 0)?;
        let id = std::str::from_utf8(&output)?.trim();
        p.check(&["gc", "--quiet", "--prune=2.weeks.ago"])?;
        p.check(&["commit-graph", "write", "--reachable", "--changed-paths"])?;
        p.check(&["commit-graph", "verify"])?;
        for root in p.roots() {
            git(root, &["commit-graph", "verify"])?;
            git(root, &["fsck", "--strict"])?;
        }
        assert_eq!(p.check(&["cat-file", "blob", id])?, data);
    }
    Ok(())
}
