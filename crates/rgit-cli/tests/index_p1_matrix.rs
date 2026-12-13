//! PWR-678. Independent fixtures from the clean-room index catalog.
//! Use Git to decode both published indexes, even after an expected failure.
use crate::support::{Result, git, git_command};
use crate::wave6_support::{Driver, command, run, success};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

struct Pair(TempDir, TempDir);

impl Pair {
    fn new(hash: &str) -> Result<Self> {
        let p = Self(tempdir()?, tempdir()?);
        p.seed(&["init", "-b", "main", "--object-format", hash])?;
        p.seed(&["config", "core.autocrlf", "false"])?;
        p.seed(&["config", "gc.auto", "0"])?;
        Ok(p)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }

    fn write(&self, path: &str, data: &str) -> Result {
        for root in self.roots() {
            let dest = root.join(path);
            fs::create_dir_all(dest.parent().ok_or("missing parent")?)?;
            fs::write(dest, data)?;
        }
        Ok(())
    }

    fn seed(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }

    fn commit(&self, message: &str) -> Result {
        self.seed(&["add", "-A"])?;
        self.seed(&["commit", "-m", message])
    }

    fn input(&self, args: &[&str], input: &[u8], code: i32) -> Result {
        let [left, right] = self.roots();
        let want = run(Driver::Git, left, args, input)?;
        let got = run(Driver::Rgit, right, args, input)?;
        assert_eq!(want.status.code(), Some(code), "git {args:?} {want:?}");
        assert_eq!(got.status.code(), Some(code), "rgit {args:?} {got:?}");
        assert_eq!(got.stdout, want.stdout, "{args:?}");
        Ok(())
    }

    fn compare(&self, args: &[&str]) -> Result {
        self.input(args, b"", 0)
    }

    fn index(&self) -> Result {
        let [left, right] = self.roots();
        for args in [["ls-files", "-svz"], ["ls-files", "--resolve-undo"]] {
            assert_eq!(
                git(right, &args)?.stdout,
                git(left, &args)?.stdout,
                "{args:?}"
            );
        }
        Ok(())
    }

    fn oid(&self, rev: &str) -> Result<String> {
        Ok(
            String::from_utf8(git(self.0.path(), &["rev-parse", rev])?.stdout)?
                .trim()
                .to_owned(),
        )
    }
}

// upstream=t0090
#[test]
fn cache_tree_rebuilt_after_split_nested_change_and_intent() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::new(hash)?;
        p.write("pkg/deep/data", "one\n")?;
        p.write("other/leaf", "untouched\n")?;
        p.commit("base")?;
        p.seed(&["write-tree"])?;
        p.compare(&["update-index", "--split-index"])?;
        p.write("pkg/deep/data", "changed\n")?;
        p.compare(&["update-index", "pkg/deep/data"])?;
        p.write("future", "not staged\n")?;
        p.compare(&["add", "-N", "future"])?;
        p.index()?;
        p.compare(&["write-tree"])?;
        p.compare(&["write-tree", "--prefix=pkg/"])?;
        p.seed(&["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t1000
#[test]
fn three_way_delete_preserves_stages_and_incoming_match() -> Result {
    let p = Pair::new("sha1")?;
    p.write("removed", "parent\n")?;
    p.write("changed", "one\n")?;
    p.commit("parent")?;
    p.seed(&["rm", "removed"])?;
    p.write("changed", "two\n")?;
    p.commit("side")?;
    p.seed(&["checkout", "--detach", "HEAD^"])?;
    p.seed(&["checkout", "main", "--", "changed"])?;
    for flags in ["-n", "-m"] {
        let mut args = vec!["read-tree", flags];
        if flags == "-n" {
            args.push("-m");
        }
        args.extend(["HEAD", "HEAD", "main"]);
        p.compare(&args)?;
        p.index()?;
    }
    p.compare(&["ls-files", "-u"])?;
    p.compare(&["read-tree", "--reset", "main"])?;
    p.compare(&["read-tree", "-m", "HEAD", "main", "main"])?;
    p.index()?;
    p.seed(&["reset", "--hard", "HEAD"])?;
    p.compare(&["read-tree", "-n", "-m", "HEAD", "main", "HEAD", "main"])?;
    p.index()?;
    p.compare(&["read-tree", "-m", "HEAD", "main", "HEAD", "main"])?;
    p.index()
}

fn revisions() -> Result<Pair> {
    let p = Pair::new("sha1")?;
    p.write("tracked", "one\n")?;
    p.write("stable", "initial\n")?;
    p.commit("base")?;
    p.write("tracked", "two\n")?;
    p.write("fresh", "new\n")?;
    p.commit("next")?;
    p.seed(&["checkout", "--detach", "HEAD^"])?;
    Ok(p)
}

// upstream=t1001
#[test]
fn two_way_index_merge_checks_dirty_and_carries_staged() -> Result {
    let p = revisions()?;
    p.write("tracked", "local edits\n")?;
    p.input(&["read-tree", "-n", "-m", "HEAD", "main"], b"", 128)?;
    p.input(&["read-tree", "-m", "HEAD", "main"], b"", 128)?;
    p.index()?;
    p.seed(&["checkout", "--", "tracked"])?;
    p.write("stable", "staged\n")?;
    p.seed(&["add", "stable"])?;
    p.compare(&["read-tree", "-m", "HEAD", "main"])?;
    p.index()
}

// upstream=t1002
#[test]
fn two_way_update_dry_run_and_reset_project_files() -> Result {
    let p = revisions()?;
    p.compare(&["read-tree", "-n", "-u", "-m", "HEAD", "main"])?;
    for root in p.roots() {
        assert!(!root.join("fresh").exists());
    }
    p.compare(&["read-tree", "-u", "-m", "HEAD", "main"])?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("fresh"))?, b"new\n");
    }
    p.write("tracked", "dirty\n")?;
    p.compare(&["read-tree", "--reset", "-u", "HEAD"])?;
    for root in p.roots() {
        assert!(!root.join("fresh").exists());
        assert_eq!(fs::read(root.join("tracked"))?, b"one\n");
    }
    p.index()
}

// upstream=t1003
#[test]
fn prefix_binding_including_empty_and_overlaps() -> Result {
    let p = revisions()?;
    p.compare(&["read-tree", "--empty"])?;
    p.compare(&["read-tree", "--prefix=", "HEAD"])?;
    p.compare(&["read-tree", "--prefix=copy/", "main"])?;
    for prefix in ["--prefix=copy/", "--prefix=/absolute/"] {
        p.input(&["read-tree", prefix, "main"], b"", 128)?;
        p.index()?;
    }
    Ok(())
}

// upstream=t1009
#[test]
fn alternate_index_missing_empty_and_locked() -> Result {
    let p = revisions()?;
    for (driver, root) in [(Driver::Git, p.0.path()), (Driver::Rgit, p.1.path())] {
        let original = fs::read(root.join(".git/index"))?;
        let alt = root.join("separate.index");
        for empty in [false, true] {
            if empty {
                fs::write(&alt, [])?;
            }
            let out = command(driver, root)
                .env("GIT_INDEX_FILE", &alt)
                .args(["read-tree", "main"])
                .output()?;
            assert!(out.status.success(), "{out:?}");
            let tree = git_command(root)
                .env("GIT_INDEX_FILE", &alt)
                .arg("write-tree")
                .output()?;
            assert!(tree.status.success(), "{tree:?}");
            assert_eq!(
                tree.stdout,
                git(root, &["rev-parse", "main^{tree}"])?.stdout
            );
        }
        let lock = root.join("separate.index.lock");
        fs::write(&lock, b"held")?;
        let before = fs::read(&alt)?;
        let out = command(driver, root)
            .env("GIT_INDEX_FILE", &alt)
            .args(["read-tree", "HEAD"])
            .output()?;
        assert!(!out.status.success());
        assert_eq!(fs::read(lock)?, b"held");
        assert_eq!(fs::read(alt)?, before);
        assert_eq!(fs::read(root.join(".git/index"))?, original);
    }
    Ok(())
}

fn sparse_pair() -> Result<Pair> {
    let p = Pair::new("sha1")?;
    p.write("inside/leaf", "here\n")?;
    p.write("outside/leaf", "there\n")?;
    p.commit("sparse")?;
    Ok(p)
}

// upstream=t1011
#[test]
fn sparse_read_tree_applies_and_overrides_patterns() -> Result {
    let p = sparse_pair()?;
    p.seed(&["config", "core.sparseCheckout", "true"])?;
    p.write(".git/info/sparse-checkout", "/inside/\n")?;
    p.compare(&["read-tree", "-n", "-m", "-u", "HEAD"])?;
    for root in p.roots() {
        assert!(root.join("outside/leaf").exists());
    }
    p.compare(&["read-tree", "-m", "-u", "HEAD"])?;
    p.index()?;
    for root in p.roots() {
        assert!(!root.join("outside/leaf").exists());
    }
    p.compare(&["read-tree", "--no-sparse-checkout", "-m", "-u", "HEAD"])?;
    for root in p.roots() {
        assert!(!root.join("outside/leaf").exists());
    }
    p.index()
}

// upstream=t1014
#[test]
fn protected_metadata_component_refused_before_publication() -> Result {
    let p = revisions()?;
    p.seed(&["config", "core.protectNTFS", "true"])?;
    p.seed(&["config", "core.protectHFS", "true"])?;
    let input = format!("100644 blob {}\t.GiT\n", p.oid(":stable")?);
    for (driver, root) in [(Driver::Git, p.0.path()), (Driver::Rgit, p.1.path())] {
        let tree = success(Driver::Git, root, &["mktree"], input.as_bytes())?;
        let before = fs::read(root.join(".git/index"))?;
        let out = run(
            driver,
            root,
            &["read-tree", String::from_utf8(tree)?.trim()],
            b"",
        )?;
        assert!(!out.status.success());
        assert_eq!(fs::read(root.join(".git/index"))?, before);
    }
    Ok(())
}

fn conflict() -> Result<Pair> {
    let p = revisions()?;
    p.write("tracked", "ours\n")?;
    p.commit("other side")?;
    p.compare(&["read-tree", "-m", "HEAD^", "HEAD", "main"])?;
    p.index()?;
    Ok(p)
}

// upstream=t1015
#[test]
fn unmerged_reset_and_resolve_undo_round_trip() -> Result {
    let p = conflict()?;
    p.compare(&["ls-files", "-u"])?;
    p.write("tracked", "resolved\n")?;
    p.compare(&["add", "tracked"])?;
    p.compare(&["ls-files", "--resolve-undo"])?;
    p.compare(&["ls-files", "-t", "--resolve-undo"])?;
    p.index()?;
    p.compare(&["update-index", "--unresolve", "tracked"])?;
    p.compare(&["ls-files", "-u"])?;
    p.compare(&["read-tree", "--reset", "HEAD"])?;
    p.index()
}

// upstream=t1016
#[test]
fn compatibility_hash_extension_never_writes_a_single_hash_index() -> Result {
    for (hash, other) in [("sha1", "sha256"), ("sha256", "sha1")] {
        let p = Pair::new(hash)?;
        p.write("data", "original\n")?;
        p.commit("base")?;
        p.write("more", "new\n")?;
        p.seed(&["config", "core.repositoryformatversion", "1"])?;
        p.seed(&["config", "extensions.compatObjectFormat", other])?;
        let root = p.1.path();
        let before = fs::read(root.join(".git/index"))?;
        let out = run(Driver::Rgit, root, &["update-index", "--add", "more"], b"")?;
        assert!(!out.status.success());
        assert_eq!(fs::read(root.join(".git/index"))?, before);
        // Git builds differ in availability of compatibility object mappings.
        let oracle = run(
            Driver::Git,
            p.0.path(),
            &["update-index", "--add", "more"],
            b"",
        )?;
        if oracle.status.success() {
            assert!(
                !git(p.0.path(), &["ls-files", "-s", "more"])?
                    .stdout
                    .is_empty()
            );
        } else {
            assert!(!oracle.stderr.is_empty());
        }
    }
    Ok(())
}

// upstream=t1022
#[test]
fn partial_clone_read_tree_fetches_missing_blobs_together() -> Result {
    let source = sparse_pair()?;
    let root = source.0.path();
    git(root, &["config", "uploadpack.allowFilter", "true"])?;
    git(root, &["config", "uploadpack.allowAnySHA1InWant", "true"])?;
    let path = root
        .to_string_lossy()
        .replace('\\', "/")
        .replace('%', "%25")
        .replace(' ', "%20");
    let url = format!(
        "file://{}{}",
        if path.starts_with('/') { "" } else { "/" },
        path
    );
    let clones = tempdir()?;
    let mut listings = Vec::new();
    for (driver, dir) in [(Driver::Git, "left"), (Driver::Rgit, "right")] {
        git(
            clones.path(),
            &["clone", "--bare", "--filter=blob:none", &url, dir],
        )?;
        let repo = clones.path().join(dir);
        let offline = |rev: &str| -> Result<bool> {
            Ok(git_command(&repo)
                .env("GIT_NO_LAZY_FETCH", "1")
                .args(["cat-file", "-e", rev])
                .output()?
                .status
                .success())
        };
        let blobs = ["HEAD:inside/leaf", "HEAD:outside/leaf"];
        for rev in blobs {
            assert!(!offline(rev)?, "{driver:?} {rev}");
        }
        success(driver, &repo, &["read-tree", "HEAD", "HEAD"], b"")?;
        // The native file transport can store the retrieved blobs loose.
        for rev in blobs {
            assert!(offline(rev)?, "{driver:?} {rev}");
        }
        listings.push(git(&repo, &["ls-files", "-s"])?.stdout);
    }
    assert_eq!(listings[0], listings[1]);
    Ok(())
}

// upstream=t1090
#[test]
fn sparse_checkout_index_can_materialize_skipped_files() -> Result {
    for mode in ["--sparse-index", "--no-sparse-index"] {
        let p = sparse_pair()?;
        p.seed(&["sparse-checkout", "set", "--cone", mode, "inside"])?;
        p.compare(&["ls-files", "--sparse", "-t"])?;
        p.compare(&["checkout-index", "--all", "--ignore-skip-worktree-bits"])?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("outside/leaf"))?, b"there\n");
        }
        p.compare(&["ls-files", "-t"])?;
        p.index()?;
    }
    Ok(())
}

// upstream=t1601
#[test]
fn null_tree_entry_never_replaces_the_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::new(hash)?;
        p.write("safe", "safe\n")?;
        p.commit("baseline")?;
        let zero = "0".repeat(p.oid(":safe")?.len());
        let input = format!("100644 blob {zero}\tinvalid\n");
        for (driver, root) in [(Driver::Git, p.0.path()), (Driver::Rgit, p.1.path())] {
            let tree = success(
                Driver::Git,
                root,
                &["mktree", "--missing"],
                input.as_bytes(),
            )?;
            let before = fs::read(root.join(".git/index"))?;
            let out = run(
                driver,
                root,
                &["read-tree", String::from_utf8(tree)?.trim()],
                b"",
            )?;
            assert!(!out.status.success());
            assert_eq!(fs::read(root.join(".git/index"))?, before);
        }
    }
    Ok(())
}

// upstream=t2100
#[test]
fn literal_path_noise_is_ignored_but_escape_fails() -> Result {
    let p = Pair::new("sha1")?;
    p.write("keep", "yes\n")?;
    p.compare(&[
        "update-index",
        "--add",
        "--",
        ".",
        "./",
        ".git/HEAD",
        "keep/",
        "keep",
    ])?;
    p.index()?;
    for path in ["../outside", "folder/../../outside", "missing"] {
        p.input(&["update-index", "--add", "--", path], b"", 128)?;
        p.index()?;
    }
    Ok(())
}

// upstream=t2102
#[test]
fn symlink_placeholder_retains_link_mode_on_update() -> Result {
    let p = revisions()?;
    p.seed(&["config", "core.symlinks", "false"])?;
    let input = format!("120000 {}\tplaceholder\n", p.oid(":stable")?);
    p.input(&["update-index", "--index-info"], input.as_bytes(), 0)?;
    p.write("placeholder", "target")?;
    p.compare(&["update-index", "placeholder"])?;
    p.compare(&["ls-files", "--cached", "--stage", "placeholder"])?;
    p.index()
}

// upstream=t2103
#[test]
fn refresh_missing_dirty_and_conflict_are_distinct() -> Result {
    let p = revisions()?;
    for root in p.roots() {
        fs::remove_file(root.join("stable"))?;
    }
    p.input(&["update-index", "--refresh"], b"", 1)?;
    p.compare(&["update-index", "--ignore-missing", "--refresh"])?;
    p.input(&["update-index", "--refresh", "--ignore-missing"], b"", 1)?;
    p.seed(&["checkout", "--", "stable"])?;
    let link = format!("160000,{},module", p.oid("HEAD")?);
    p.seed(&["update-index", "--add", "--cacheinfo", &link])?;
    p.input(&["update-index", "--refresh"], b"", 1)?;
    p.compare(&["update-index", "--ignore-submodules", "--refresh"])?;
    for root in p.roots() {
        fs::create_dir(root.join("module"))?;
    }
    p.compare(&["update-index", "--refresh"])?;
    p.write("tracked", "modified\n")?;
    p.input(&["update-index", "--ignore-missing", "--refresh"], b"", 1)?;
    p.index()?;
    let p = conflict()?;
    p.seed(&["checkout-index", "-a", "-f"])?;
    p.compare(&["update-index", "--unmerged", "--refresh"])?;
    p.index()
}

// upstream=t2106
#[test]
fn assume_unchanged_survives_unrelated_edits_and_hard_reset() -> Result {
    let p = revisions()?;
    p.compare(&["update-index", "--assume-unchanged", "tracked"])?;
    p.write("tracked", "private\n")?;
    p.write("stable", "next\n")?;
    p.compare(&["update-index", "stable"])?;
    p.compare(&["ls-files", "-v"])?;
    p.compare(&["update-index", "--refresh"])?;
    p.input(&["reset", "--hard", "main"], b"", 128)?;
    p.index()?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("tracked"))?, b"private\n");
    }
    p.compare(&["reset", "--hard", "HEAD"])?;
    p.index()?;
    p.compare(&["reset", "--hard", "main"])?;
    p.index()?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("tracked"))?, b"two\n");
    }
    Ok(())
}

// upstream=t2107
#[test]
fn cacheinfo_verbose_both_spellings_and_versions() -> Result {
    let p = revisions()?;
    let id = p.oid(":stable")?;
    p.input(&["update-index", "--nonsense"], b"", 129)?;
    p.compare(&[
        "update-index",
        "--add",
        "--verbose",
        "--cacheinfo",
        "100644",
        &id,
        "second",
    ])?;
    p.compare(&[
        "update-index",
        "--verbose",
        "--cacheinfo",
        &format!("100644,{id},tracked"),
    ])?;
    #[cfg(unix)]
    p.compare(&["update-index", "--verbose", "--chmod=+x", "stable"])?;
    for version in ["4", "2"] {
        p.compare(&["update-index", "--index-version", version])?;
        p.compare(&["update-index", "--show-index-version"])?;
        p.index()?;
    }
    Ok(())
}

// upstream=t3001
#[test]
fn exclude_precedence_and_per_directory_rules() -> Result {
    let p = Pair::new("sha1")?;
    p.write(".git/info/list", "*.log\n")?;
    p.write("pkg/.rules", "!keep.log\nlocal\n")?;
    for file in [
        "pkg/keep.log",
        "pkg/drop.log",
        "pkg/local",
        "pkg/ordinary",
        "top.log",
    ] {
        p.write(file, "content\n")?;
    }
    for option in ["-o", "-oi"] {
        p.compare(&[
            "ls-files",
            option,
            "--exclude-from=.git/info/list",
            "--exclude-per-directory=.rules",
            "--exclude=ordinary",
        ])?;
    }
    p.compare(&["ls-files", "-o", "--exclude=*.log", "--exclude=!keep.log"])?;
    Ok(())
}

// upstream=t3004
#[test]
fn basic_listing_empty_stage_and_unknown_option() -> Result {
    let p = Pair::new("sha1")?;
    p.compare(&["ls-files"])?;
    p.write("space here", "text\n")?;
    p.seed(&["add", "."])?;
    p.compare(&["ls-files", "-s", "space here"])?;
    p.input(&["ls-files", "--nonsense"], b"", 129)
}

// upstream=t3005
#[test]
fn relative_includes_and_untracked_pathspecs() -> Result {
    let p = sparse_pair()?;
    p.write("inside/new", "extra\n")?;
    p.write("top", "untracked\n")?;
    for args in [
        &[
            "ls-files",
            "-c",
            "--error-unmatch",
            "leaf",
            "../outside/leaf",
        ][..],
        &["ls-files", "-o", "--error-unmatch", "new", "../top"],
        &["ls-files", "--format=%(path)", "../outside/leaf"],
    ] {
        let want = git(&p.0.path().join("inside"), args)?;
        let got = success(Driver::Rgit, &p.1.path().join("inside"), args, b"")?;
        assert_eq!(got, want.stdout, "{args:?}");
    }
    Ok(())
}

// upstream=t3006
#[test]
fn long_index_path_is_not_truncated() -> Result {
    let p = revisions()?;
    let path = format!("{}leaf", "segment/".repeat(525));
    let input = format!("100644 {}\t{path}\n", p.oid(":stable")?);
    p.input(
        &["update-index", "--add", "--index-info"],
        input.as_bytes(),
        0,
    )?;
    p.compare(&["ls-files", "-z"])?;
    p.index()
}

// upstream=t3008
#[test]
fn lazy_name_lookup_handles_many_shared_prefixes() -> Result {
    use std::fmt::Write;
    let p = revisions()?;
    let id = p.oid(":stable")?;
    let mut input = String::new();
    for i in (0..2300).rev() {
        writeln!(input, "100644 {id}\tdata/group{:02}/file{i:04}", i % 32)?;
    }
    p.input(&["update-index", "--index-info"], input.as_bytes(), 0)?;
    p.compare(&["ls-files", "data/group15/"])?;
    p.index()
}

// upstream=t3011
#[test]
fn directory_walk_respects_common_prefix_and_empty_directories() -> Result {
    let p = Pair::new("sha1")?;
    p.write("prefix/item", "content\n")?;
    p.write("prefix-long/item", "content\n")?;
    p.write("prefix/.gitignore", "*.log\n")?;
    p.write("prefix/nested/omit.log", "skip\n")?;
    for root in p.roots() {
        fs::create_dir_all(root.join("prefix/empty"))?;
    }
    for args in [
        &["ls-files", "-o", "--exclude-standard", "prefix/"][..],
        &["ls-files", "-o", "--directory", "prefix/nested/"],
        &[
            "ls-files",
            "-o",
            "--directory",
            "--no-empty-directory",
            "prefix/",
        ],
        &["ls-files", "-o", "prefix-long/"],
    ] {
        p.compare(args)?;
    }
    Ok(())
}

// upstream=t3012
#[test]
fn deduplicate_conflicts_and_deleted_modified_rows_unless_tagged() -> Result {
    let p = conflict()?;
    p.compare(&["ls-files", "--deduplicate"])?;
    p.seed(&["read-tree", "--reset", "HEAD"])?;
    for root in p.roots() {
        fs::remove_file(root.join("stable"))?;
    }
    for flags in ["-dm", "-dmt", "-dmc"] {
        p.compare(&["ls-files", flags, "--deduplicate"])?;
    }
    Ok(())
}

// upstream=t3013
#[test]
fn format_atoms_eol_sizes_debug_and_conflicts() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::new(hash)?;
        p.write("words here", "a line\n")?;
        p.write("second", "second line\n")?;
        p.commit("base")?;
        p.write("second", "new content\r\n")?;
        for format in [
            "%(objectmode) %(objectname) %(stage)%x09%(path)",
            "%(objecttype) %(objectsize) %(objectsize:padded) %% %x00%(path)",
            "%(eolinfo:index)|%(eolinfo:worktree)|%(eolattr)|%(path)",
        ] {
            p.compare(&["ls-files", &format!("--format={format}")])?;
        }
        p.compare(&["ls-files", "--format=%(path)", "-m"])?;
        p.compare(&["ls-files", "--format=%(objectname)", "--abbrev=8"])?;
        let args = ["ls-files", "--format=%(path)", "--debug"];
        let root = p.1.path();
        assert_eq!(
            success(Driver::Rgit, root, &args, b"")?,
            git(root, &args)?.stdout
        );
        for flag in [
            "-s",
            "-o",
            "-k",
            "-t",
            "--resolve-undo",
            "--deduplicate",
            "--eol",
        ] {
            p.input(&["ls-files", "--format=%(objectname)", flag], b"", 129)?;
        }
    }
    Ok(())
}

// upstream=t3020
#[test]
fn error_unmatch_keeps_successful_rows_and_reports_missing() -> Result {
    let p = revisions()?;
    p.compare(&["ls-files", "--error-unmatch", "tra*"])?;
    let args = ["ls-files", "--error-unmatch", "stable", "absent", "another"];
    p.input(&args, b"", 1)?;
    assert_eq!(
        run(Driver::Rgit, p.1.path(), &args, b"")?.stderr,
        run(Driver::Git, p.0.path(), &args, b"")?.stderr
    );
    Ok(())
}

// upstream=t3060
#[test]
fn with_tree_adds_only_historical_paths_and_rejects_stage() -> Result {
    let p = revisions()?;
    p.compare(&["ls-files", "--with-tree=main", "-t"])?;
    p.compare(&["ls-files", "--with-tree=main", "--error-unmatch", "fresh"])?;
    for flag in ["-s", "-u", "--recurse-submodules"] {
        p.input(&["ls-files", "--with-tree=HEAD", flag], b"", 128)?;
    }
    p.index()?;
    let p = conflict()?;
    p.compare(&[
        "ls-files",
        "--with-tree=HEAD",
        "--format=%(stage) %(objectname) %(path)",
    ])?;
    p.index()
}

#[cfg(debug_assertions)]
#[test]
fn alternate_index_interruption_preserves_both_snapshots() -> Result {
    let p = revisions()?;
    let root = p.1.path();
    let original = fs::read(root.join(".git/index"))?;
    let alternate = root.join("review.index");
    fs::write(&alternate, &original)?;
    for point in ["read-tree.before-lock", "read-tree.before-worktree"] {
        let output = command(Driver::Rgit, root)
            .env("GIT_INDEX_FILE", &alternate)
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .args(["read-tree", "main"])
            .output()?;
        assert_eq!(output.status.code(), Some(128), "{output:?}");
        assert_eq!(fs::read(&alternate)?, original);
        assert!(!root.join("review.index.lock").exists());
    }
    let retry = command(Driver::Rgit, root)
        .env("GIT_INDEX_FILE", &alternate)
        .args(["read-tree", "main"])
        .output()?;
    assert!(retry.status.success(), "{retry:?}");
    assert_ne!(fs::read(&alternate)?, original);
    assert_eq!(fs::read(root.join(".git/index"))?, original);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn mapped_change_prevents_index_only_merge_and_assumed_replacement() -> Result {
    let gate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let p = Pair::new("sha1")?;
        p.write("mapped", &"A".repeat(8192))?;
        p.commit("before")?;
        p.write("mapped", &"B".repeat(8192))?;
        p.commit("after")?;
        p.seed(&["checkout", "--detach", "HEAD^"])?;
        let root = p.1.path();
        let mut check = std::process::Command::new("python3");
        check.arg(&gate).arg(root).arg(phase);
        for args in [
            &["read-tree", "-m", "HEAD", "main"][..],
            &["update-index", "--assume-unchanged", "mapped"],
            &["reset", "--hard", "main"],
        ] {
            check
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(args);
        }
        let output = check.output()?;
        assert!(output.status.success(), "{output:?}");
        let evidence = String::from_utf8(output.stdout)?;
        if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{evidence}");
            continue;
        }
        assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
        let codes = evidence
            .lines()
            .filter_map(|line| line.strip_prefix("RESULT "))
            .filter_map(|s| s.split_whitespace().next())
            .collect::<Vec<_>>();
        assert_eq!(codes, ["128", "0", "128"], "{phase} {evidence}");
        assert_eq!(fs::read(root.join("mapped"))?, vec![b'A' ^ 1; 8192]);
        assert_eq!(git(root, &["show", ":mapped"])?.stdout, vec![b'A'; 8192]);
    }
    Ok(())
}
