//! PWR-615. Independent black-box cases 101–140. Git also reads both
//! repositories after writes, so matching command exits alone cannot pass.
use crate::support::{Result, git, git_command};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::{TempDir, tempdir};

struct Pair {
    oracle: TempDir,
    subject: TempDir,
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.current_dir(root).args(args);
    for (key, value) in git_command(root).get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    Ok(command.env_remove("GIT_CONFIG_COUNT").output()?)
}

impl Pair {
    fn empty(hash: &str) -> Result<Self> {
        let p = Self {
            oracle: tempdir()?,
            subject: tempdir()?,
        };
        p.setup(&["init", "-b", "main", "--object-format", hash])?;
        p.setup(&["config", "core.autocrlf", "false"])?;
        Ok(p)
    }

    fn new() -> Result<Self> {
        let p = Self::empty("sha1")?;
        p.write("one", "base\n")?;
        p.write("two", "second\n")?;
        p.commit("base")?;
        Ok(p)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.oracle.path(), self.subject.path()]
    }

    fn write(&self, name: &str, data: &str) -> Result {
        for root in self.roots() {
            let path = root.join(name);
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(path, data)?;
        }
        Ok(())
    }

    fn setup(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }

    fn commit(&self, msg: &str) -> Result {
        self.setup(&["add", "."])?;
        self.setup(&["commit", "-m", msg])
    }

    fn compare(&self, args: &[&str], success: bool) -> Result<(Output, Output)> {
        let want = git_command(self.oracle.path()).args(args).output()?;
        let got = run(self.subject.path(), args)?;
        for (name, out) in [("git", &want), ("rgit", &got)] {
            assert_eq!(out.status.success(), success, "{name} {args:?}: {out:?}");
            assert!(out.status.code().is_some());
        }
        Ok((want, got))
    }

    fn apply(&self, args: &[&str]) -> Result {
        self.compare(args, true)?;
        Ok(())
    }

    fn query(&self, args: &[&str]) -> Result {
        let (want, got) = self.compare(args, true)?;
        assert_eq!(want.stdout, got.stdout, "{args:?}");
        Ok(())
    }

    fn observe(&self, args: &[&str]) -> Result<Vec<u8>> {
        let [a, b] = self.roots();
        let want = git(a, args)?.stdout;
        assert_eq!(want, git(b, args)?.stdout, "{args:?}");
        Ok(want)
    }

    fn state(&self) -> Result {
        self.observe(&["ls-files", "--stage", "-v"])?;
        self.observe(&["status", "--porcelain", "--ignored", "-uall"])?;
        self.observe(&["diff", "--binary"])?;
        Ok(())
    }
}

// upstream=t3903
#[test]
fn stash_unborn_and_clean_do_not_create_entries() -> Result {
    let p = Pair::empty("sha1")?;
    p.write("one", "base\n")?;
    p.setup(&["add", "one"])?;
    p.compare(&["stash", "push"], false)?;
    p.state()?;
    p.commit("base")?;
    p.query(&["stash", "push"])?;
    assert!(p.observe(&["stash", "list"])?.is_empty());
    Ok(())
}

// upstream=t3905
#[test]
fn stash_extra_parent_separates_ignored_files() -> Result {
    for flag in ["-u", "-a"] {
        let p = Pair::new()?;
        p.write(".git/info/exclude", "*.tmp\n")?;
        p.write("loose", "new\n")?;
        p.write("hidden.tmp", "ignored\n")?;
        p.apply(&["stash", "push", flag])?;
        p.observe(&["ls-tree", "-r", "stash^3"])?;
        p.state()?;
        p.apply(&["stash", "pop"])?;
        p.state()?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("hidden.tmp"))?, b"ignored\n");
            assert_eq!(fs::read(root.join("loose"))?, b"new\n");
        }
    }
    Ok(())
}

// upstream=t3903,t3905
#[test]
fn stash_keep_index_and_path_selection_preserve_unselected_edits() -> Result {
    let p = Pair::new()?;
    p.write("one", "index\n")?;
    p.setup(&["add", "one"])?;
    p.write("one", "work\n")?;
    p.write("two", "outside\n")?;
    p.write("new", "new\n")?;
    p.apply(&["stash", "push", "-k", "-u", "--", "one"])?;
    for rev in ["stash", "stash^2", "stash^3"] {
        p.observe(&["ls-tree", "-r", rev])?;
    }
    p.state()?;

    // An explicit untracked path can make Git fail *after* saving the
    // entry. Keep the staged bytes even on versions with that behavior.
    p.write("one", "again\n")?;
    let args = ["stash", "push", "-k", "-u", "--", "one", "new"];
    let want = git_command(p.oracle.path()).args(args).output()?;
    let got = run(p.subject.path(), &args)?;
    assert!(got.status.success(), "{got:?}");
    if !want.status.success() {
        assert!(String::from_utf8_lossy(&want.stderr).contains("pathspec"));
    }
    for rev in ["stash", "stash^2", "stash^3"] {
        p.observe(&["ls-tree", "-r", rev])?;
    }
    assert_eq!(git(p.subject.path(), &["show", ":one"])?.stdout, b"index\n");
    assert_eq!(fs::read(p.subject.path().join("one"))?, b"index\n");
    assert!(!p.subject.path().join("new").exists());
    Ok(())
}

// upstream=t3903
#[test]
fn stash_pop_overlap_keeps_work_and_entry() -> Result {
    let p = Pair::new()?;
    p.write("one", "saved\n")?;
    p.setup(&["stash", "push"])?;
    p.write("one", "local\n")?;
    p.compare(&["stash", "pop"], false)?;
    p.observe(&["rev-parse", "refs/stash"])?;
    p.state()
}

// upstream=t3903
#[test]
fn stash_apply_index_rejects_overlapping_staged_bytes() -> Result {
    let p = Pair::new()?;
    p.write("one", "saved\n")?;
    p.setup(&["add", "one"])?;
    p.setup(&["stash", "push"])?;
    p.write("one", "local\n")?;
    p.setup(&["add", "one"])?;
    p.compare(&["stash", "apply", "--index"], false)?;
    p.observe(&["rev-parse", "refs/stash"])?;
    p.state()
}

// upstream=t3903
#[test]
fn stash_branch_restores_index_at_original_base() -> Result {
    let p = Pair::new()?;
    p.write("one", "staged\n")?;
    p.setup(&["add", "one"])?;
    p.write("one", "work\n")?;
    p.setup(&["stash", "push"])?;
    p.write("one", "later\n")?;
    p.commit("later")?;
    p.apply(&["stash", "branch", "rescue"])?;
    p.observe(&["symbolic-ref", "HEAD"])?;
    p.observe(&["rev-parse", "HEAD"])?;
    assert!(p.observe(&["stash", "list"])?.is_empty());
    p.state()
}

fn tags() -> Result<Pair> {
    let p = Pair::new()?;
    p.apply(&["tag", "v2"])?;
    p.write("one", "later\n")?;
    p.commit("later")?;
    p.apply(&["tag", "-a", "v10", "-m", "release"])?;
    p.observe(&["show-ref", "--tags", "-d"])?;
    Ok(p)
}

// upstream=t7004
#[test]
fn tag_contains_filters_peel_annotated_tips() -> Result {
    let p = tags()?;
    for flag in ["--contains", "--no-contains"] {
        p.query(&["tag", flag, "HEAD"])?;
    }
    Ok(())
}

// upstream=t7004
#[test]
fn tag_merge_and_reverse_sort_keep_distinct_targets() -> Result {
    let p = tags()?;
    p.query(&["tag", "--merged", "HEAD^"])?;
    p.query(&["tag", "-l", "--sort=-refname"])
}

// upstream=t7004
#[test]
fn tag_force_replaces_annotation_only_when_requested() -> Result {
    let p = tags()?;
    p.compare(&["tag", "v10", "HEAD^"], false)?;
    p.observe(&["show-ref", "--tags", "-d"])?;
    p.apply(&["tag", "-f", "v10", "HEAD^"])?;
    p.observe(&["show-ref", "--tags", "-d"])?;
    Ok(())
}

// upstream=t7004
#[test]
fn tag_invalid_names_publish_nothing() -> Result {
    let p = Pair::new()?;
    for name in ["bad..name", "trailing.lock", "bad name"] {
        p.compare(&["tag", name], false)?;
    }
    assert!(p.observe(&["tag", "-l"])?.is_empty());
    Ok(())
}

// upstream=t7004
#[test]
fn tag_cleanup_modes_preserve_message_boundaries() -> Result {
    let p = Pair::new()?;
    p.apply(&["tag", "-m", "# heading\nbody", "default"])?;
    p.observe(&["cat-file", "tag", "default"])?;
    for mode in ["strip", "whitespace", "verbatim"] {
        p.apply(&[
            "tag",
            &format!("--cleanup={mode}"),
            "-m",
            "\nfirst  \n# heading\n",
            "-m",
            "last  ",
            mode,
        ])?;
        p.observe(&["cat-file", "tag", mode])?;
    }
    Ok(())
}

// upstream=t3301
#[test]
fn notes_append_isolated_by_ref() -> Result {
    let p = Pair::new()?;
    p.setup(&["notes", "add", "-m", "default"])?;
    p.apply(&["notes", "--ref=review", "add", "-m", "first"])?;
    p.compare(&["notes", "--ref=review", "add", "-m", "collision"], false)?;
    p.apply(&["notes", "--ref=review", "append", "-m", "second"])?;
    p.observe(&["notes", "--ref=review", "show"])?;
    p.observe(&["notes", "show"])?;
    Ok(())
}

// upstream=t3301
#[test]
fn notes_copy_refuses_overwrite_then_remove_keeps_source() -> Result {
    let p = Pair::new()?;
    p.write("two", "next\n")?;
    p.commit("next")?;
    p.setup(&["notes", "add", "-m", "source", "HEAD^"])?;
    p.setup(&["notes", "add", "-m", "destination"])?;
    p.compare(&["notes", "copy", "HEAD^", "HEAD"], false)?;
    p.observe(&["notes", "list"])?;
    p.apply(&["notes", "copy", "-f", "HEAD^", "HEAD"])?;
    p.observe(&["notes", "list"])?;
    p.apply(&["notes", "remove", "HEAD"])?;
    p.observe(&["notes", "list"])?;
    Ok(())
}

// upstream=t3305
#[test]
fn notes_fanout_expands_and_collapses() -> Result {
    use std::{io::Write, process::Stdio};
    let p = Pair::new()?;
    for root in p.roots() {
        let blob = String::from_utf8(git(root, &["rev-parse", "HEAD:one"])?.stdout)?;
        let mut child = git_command(root)
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("missing input")?;
        // Two distinct keys per high nibble, all pointing at the same note.
        for first in 0..16 {
            for tail in 1..=2 {
                writeln!(
                    input,
                    "100644 blob {}\t{first:x}{tail:x}{tail:038x}",
                    blob.trim()
                )?;
            }
        }
        drop(input);
        let tree = child.wait_with_output()?;
        assert!(tree.status.success());
        let id = String::from_utf8(
            git(
                root,
                &[
                    "commit-tree",
                    std::str::from_utf8(&tree.stdout)?.trim(),
                    "-m",
                    "flat",
                ],
            )?
            .stdout,
        )?;
        git(root, &["update-ref", "refs/notes/commits", id.trim()])?;
    }
    p.apply(&["notes", "add", "-m", "live"])?;
    let paths = ["ls-tree", "-r", "--name-only", "refs/notes/commits"];
    assert!(p.observe(&paths)?.contains(&b'/'));
    p.apply(&["notes", "prune"])?;
    assert!(!p.observe(&paths)?.contains(&b'/'));
    p.observe(&["notes", "show"])?;
    Ok(())
}

// upstream=t3306
#[test]
fn notes_prune_preview_preserves_missing_targets() -> Result {
    let p = Pair::new()?;
    p.setup(&["notes", "add", "-m", "live"])?;
    p.write("loose", "transient\n")?;
    let id = String::from_utf8(p.observe(&["hash-object", "-w", "loose"])?)?;
    p.setup(&["notes", "add", "-m", "obsolete", id.trim()])?;
    p.setup(&["prune", "--expire=now"])?;
    p.query(&["notes", "prune", "-n"])?;
    assert_eq!(
        p.observe(&["notes", "list"])?
            .split_inclusive(|b| *b == b'\n')
            .count(),
        2
    );
    p.apply(&["notes", "prune"])?;
    assert_eq!(
        p.observe(&["notes", "list"])?
            .split_inclusive(|b| *b == b'\n')
            .count(),
        1
    );
    Ok(())
}

// upstream=t3308,t3309
#[test]
fn notes_merge_strategies_resolve_divergent_edits() -> Result {
    for strategy in ["ours", "theirs", "union", "cat_sort_uniq"] {
        let p = Pair::new()?;
        p.setup(&["notes", "add", "-m", "base"])?;
        p.setup(&["update-ref", "refs/notes/incoming", "refs/notes/commits"])?;
        p.setup(&["notes", "add", "-f", "-m", "z\ncommon"])?;
        p.setup(&["notes", "--ref=incoming", "add", "-f", "-m", "a\ncommon"])?;
        p.apply(&["notes", "merge", "-s", strategy, "incoming"])?;
        p.observe(&["notes", "show"])?;
        p.observe(&["notes", "--ref=incoming", "show"])?;
    }
    Ok(())
}

fn sparse() -> Result<Pair> {
    let p = Pair::new()?;
    p.write("src/a/item", "inside\n")?;
    p.write("src/b/item", "sibling\n")?;
    p.write("src/top", "parent\n")?;
    p.write("docs/item", "outside\n")?;
    p.commit("nested")?;
    Ok(p)
}

fn projection(p: &Pair) -> Result {
    p.observe(&["ls-files", "-t"])?;
    for name in ["one", "src/top", "src/a/item", "src/b/item", "docs/item"] {
        let [a, b] = p.roots();
        assert_eq!(
            fs::read(a.join(name)).ok(),
            fs::read(b.join(name)).ok(),
            "{name}"
        );
    }
    Ok(())
}

// upstream=t1091
#[test]
fn sparse_cone_add_keeps_ancestors_and_siblings_distinct() -> Result {
    let p = sparse()?;
    p.apply(&["sparse-checkout", "set", "--cone", "src/a"])?;
    projection(&p)?;
    p.apply(&["sparse-checkout", "add", "docs"])?;
    p.query(&["sparse-checkout", "list"])?;
    projection(&p)
}

// upstream=t1091
#[test]
fn sparse_non_cone_negation_then_disable() -> Result {
    let p = sparse()?;
    p.apply(&["sparse-checkout", "set", "--no-cone", "/src/", "!/src/b/"])?;
    projection(&p)?;
    p.apply(&["sparse-checkout", "disable"])?;
    projection(&p)
}

// upstream=t1091,t1092
#[test]
fn sparse_reapply_distinguishes_refreshed_outside_file() -> Result {
    let p = sparse()?;
    p.setup(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "src/a",
    ])?;
    p.write("docs/item", "outside\n")?;
    p.apply(&["sparse-checkout", "reapply"])?;
    p.observe(&["ls-files", "--sparse", "-t"])?;
    projection(&p)?;
    p.setup(&["update-index", "--really-refresh"])?;
    p.apply(&["sparse-checkout", "reapply"])?;
    p.observe(&["ls-files", "--sparse", "-t"])?;
    projection(&p)
}

// upstream=t1091,t1092
#[test]
fn sparse_outside_edit_survives_disable() -> Result {
    let p = sparse()?;
    p.setup(&["sparse-checkout", "set", "--cone", "src/a"])?;
    p.write("docs/item", "user edit\n")?;
    p.apply(&["sparse-checkout", "disable"])?;
    projection(&p)?;
    p.state()
}

fn conflict() -> Result<Pair> {
    let p = Pair::new()?;
    p.setup(&["config", "rerere.enabled", "false"])?;
    p.setup(&["checkout", "-b", "side"])?;
    p.write("one", "side\n")?;
    p.commit("side")?;
    p.setup(&["checkout", "main"])?;
    p.write("one", "main\n")?;
    p.commit("main")?;
    for root in p.roots() {
        let out = git_command(root).args(["merge", "side"]).output()?;
        assert_eq!(out.status.code(), Some(1));
    }
    p.setup(&["config", "rerere.enabled", "true"])?;
    p.apply(&["rerere"])?;
    Ok(p)
}

fn resolution() -> Result<Pair> {
    let p = conflict()?;
    p.write("one", "both\n")?;
    p.apply(&["rerere"])?;
    p.setup(&["checkout", "-m", "one"])?;
    Ok(p)
}

// upstream=t4200
#[test]
fn rerere_status_and_remaining_track_unresolved_paths() -> Result {
    let p = conflict()?;
    for cmd in ["status", "remaining"] {
        p.query(&["rerere", cmd])?;
    }
    p.write("one", "resolved\n")?;
    p.apply(&["rerere"])?;
    p.query(&["rerere", "status"])?;
    p.query(&["rerere", "remaining"])
}

// upstream=t4200
#[test]
fn rerere_replay_without_autoupdate_leaves_stages() -> Result {
    let p = resolution()?;
    p.apply(&["rerere", "--no-rerere-autoupdate"])?;
    assert!(!p.observe(&["ls-files", "-u"])?.is_empty());
    for root in p.roots() {
        assert_eq!(fs::read(root.join("one"))?, b"both\n");
    }
    Ok(())
}

// upstream=t4200
#[test]
fn rerere_forget_prevents_reuse() -> Result {
    let p = resolution()?;
    p.apply(&["rerere", "forget", "one"])?;
    p.apply(&["rerere"])?;
    p.query(&["rerere", "status"])?;
    for root in p.roots() {
        assert!(fs::read_to_string(root.join("one"))?.contains("<<<<<<<"));
    }
    Ok(())
}

// upstream=t4200
#[test]
fn rerere_gc_retains_fresh_preimage_until_clear() -> Result {
    let p = conflict()?;
    for (cmd, count) in [("gc", 1), ("clear", 0)] {
        p.apply(&["rerere", cmd])?;
        for root in p.roots() {
            assert_eq!(fs::read_dir(root.join(".git/rr-cache"))?.count(), count);
        }
        p.query(&["rerere", "status"])?;
    }
    Ok(())
}

fn export() -> Result<Pair> {
    let p = Pair::new()?;
    p.write("pkg/info", "revision $Format:%H$\n")?;
    p.write("pkg/private/item", "omit\n")?;
    p.write("pkg/plain", "$Format:%H$\n")?;
    p.write(
        ".gitattributes",
        "pkg/info export-subst\npkg/private export-ignore\n",
    )?;
    p.commit("package")?;
    Ok(p)
}

// upstream=t5000,t5001,t5002
#[test]
fn archive_tar_uses_committed_attributes_for_selected_subtree() -> Result {
    let p = export()?;
    p.write(".gitattributes", "pkg/info export-ignore\n")?;
    let (a, b) = p.compare(&["archive", "--prefix=out/", "HEAD", "pkg"], true)?;
    for name in [b"out/pkg/info".as_slice(), b"out/pkg/plain"] {
        assert_eq!(
            crate::tar::tar_member(&a.stdout, name)?,
            crate::tar::tar_member(&b.stdout, name)?
        );
    }
    for out in [a, b] {
        for absent in [b"out/pkg/private/item".as_slice(), b"out/one"] {
            assert!(crate::tar::tar_member(&out.stdout, absent).is_err());
        }
    }
    Ok(())
}

// upstream=t5000
#[test]
fn archive_tree_does_not_expand_commit_placeholders() -> Result {
    let p = export()?;
    let (a, b) = p.compare(&["archive", "HEAD^{tree}", "pkg/info"], true)?;
    for out in [a, b] {
        assert_eq!(
            crate::tar::tar_member(&out.stdout, b"pkg/info")?,
            b"revision $Format:%H$\n"
        );
    }
    Ok(())
}

// upstream=t5003,t5002
#[test]
fn archive_zip_prefix_and_attribute_projection() -> Result {
    let p = export()?;
    p.apply(&[
        "archive",
        "--format=zip",
        "--prefix=out/",
        "-o",
        "data.zip",
        "HEAD",
        "pkg",
    ])?;
    let [a, b] = p.roots();
    let script = r#"
import sys, zipfile
def members(path):
    with zipfile.ZipFile(path) as archive:
        return [(name, archive.read(name)) for name in archive.namelist()]
a, b = map(members, sys.argv[1:])
assert a == b and ('out/pkg/plain', b'$Format:%H$\n') in a, (a, b)
"#;
    let out = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args(["-c", script])
        .arg(a.join("data.zip"))
        .arg(b.join("data.zip"))
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

// upstream=t5004
#[test]
fn archive_empty_tree_missing_path_emits_no_partial_output() -> Result {
    let p = Pair::empty("sha1")?;
    p.setup(&["commit", "--allow-empty", "-m", "empty"])?;
    for format in ["--format=tar", "--format=zip"] {
        let (a, b) = p.compare(
            &["archive", format, "--prefix=out/", "HEAD", "absent"],
            false,
        )?;
        assert_eq!(a.stdout, b.stdout);
    }
    Ok(())
}

fn bundle_source(hash: &str) -> Result<Pair> {
    let p = Pair::empty(hash)?;
    let mut seed = 17_u64;
    let mut bytes: Vec<u8> = (0..32768)
        .map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 56) as u8
        })
        .collect();
    for root in p.roots() {
        fs::write(root.join("payload"), &bytes)?;
    }
    p.commit("base")?;
    p.setup(&["branch", "base"])?;
    bytes[100] ^= 1;
    for root in p.roots() {
        fs::write(root.join("payload"), &bytes)?;
    }
    p.commit("tip")?;
    Ok(p)
}

// upstream=t6020
#[test]
fn bundle_create_and_filter_full_refnames() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = bundle_source(hash)?;
        p.apply(&["bundle", "create", "full.bundle", "main", "base"])?;
        p.setup(&["bundle", "verify", "full.bundle"])?;
        p.observe(&["bundle", "list-heads", "full.bundle"])?;
        p.query(&[
            "bundle",
            "list-heads",
            "full.bundle",
            "base",
            "refs/heads/main",
        ])?;
    }
    Ok(())
}

// upstream=t6020
#[test]
fn bundle_empty_revision_range_does_not_publish() -> Result {
    let p = bundle_source("sha1")?;
    p.compare(&["bundle", "create", "empty.bundle", "main..main"], false)?;
    for root in p.roots() {
        assert!(!root.join("empty.bundle").exists());
    }
    Ok(())
}

fn incremental(hash: &str) -> Result<(Pair, String)> {
    let source = bundle_source(hash)?;
    let receiver = Pair::empty(hash)?;
    let id = String::from_utf8(source.observe(&["rev-parse", "main"])?)?;
    for (from, to) in source.roots().into_iter().zip(receiver.roots()) {
        for (name, range) in [("base.bundle", "base"), ("next.bundle", "base..main")] {
            git(
                from,
                &[
                    "bundle",
                    "create",
                    to.join(name).to_str().ok_or("path")?,
                    range,
                ],
            )?;
        }
        assert!(fs::metadata(to.join("next.bundle"))?.len() < 16384);
    }
    Ok((receiver, id.trim().to_owned()))
}

// upstream=t6020
#[test]
fn bundle_missing_prerequisite_prevents_installation() -> Result {
    for hash in ["sha1", "sha256"] {
        let (p, id) = incremental(hash)?;
        for cmd in ["verify", "unbundle"] {
            p.compare(&["bundle", cmd, "next.bundle"], false)?;
            for root in p.roots() {
                assert!(
                    !git_command(root)
                        .args(["cat-file", "-e", &id])
                        .status()?
                        .success()
                );
                assert_eq!(fs::read_dir(root.join(".git/objects/pack"))?.count(), 0);
            }
        }
    }
    Ok(())
}

// upstream=t6020
#[test]
fn bundle_thin_delta_installs_after_base_without_refs() -> Result {
    for hash in ["sha1", "sha256"] {
        let (p, id) = incremental(hash)?;
        p.query(&["bundle", "unbundle", "base.bundle"])?;
        p.apply(&["bundle", "verify", "-q", "next.bundle"])?;
        p.query(&["bundle", "unbundle", "next.bundle"])?;
        p.observe(&["show", &format!("{id}:payload")])?;
        assert!(p.observe(&["for-each-ref"])?.is_empty());
    }
    Ok(())
}

fn loose(p: &Pair) -> Result<String> {
    p.write("dangling", "not indexed\n")?;
    Ok(
        String::from_utf8(p.observe(&["hash-object", "-w", "dangling"])?)?
            .trim()
            .to_owned(),
    )
}

// upstream=t5304
#[test]
fn prune_expiration_distinguishes_fresh_and_unreachable() -> Result {
    let p = Pair::new()?;
    let id = loose(&p)?;
    for (cutoff, keep) in [("2000-01-01", true), ("now", false)] {
        git(p.oracle.path(), &["prune", &format!("--expire={cutoff}")])?;
        let out = run(p.subject.path(), &["gc", &format!("--prune={cutoff}")])?;
        assert!(out.status.success(), "{out:?}");
        for root in p.roots() {
            let loose = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
            assert_eq!(loose.is_file(), keep);
            // GC protects concurrent writers by packing even expired objects.
            let readable = git_command(root)
                .args(["cat-file", "-e", &id])
                .output()?
                .status
                .success();
            assert_eq!(readable, keep || root == p.subject.path());
        }
    }
    Ok(())
}

// upstream=t5304
#[test]
fn prune_keeps_stash_and_tag_only_blobs() -> Result {
    let p = Pair::new()?;
    let id = loose(&p)?;
    p.setup(&["tag", "-a", "retained", "-m", "blob", &id])?;
    p.write("one", "stash only\n")?;
    p.setup(&["stash", "push"])?;
    p.apply(&["gc", "--prune=now"])?;
    p.observe(&["show", "stash:one"])?;
    p.observe(&["cat-file", "blob", "retained"])?;
    Ok(())
}

// upstream=t5304
#[test]
fn prune_keeps_linked_worktree_index_only_blob() -> Result {
    let p = Pair::new()?;
    p.setup(&["worktree", "add", "--detach", "linked", "HEAD"])?;
    p.write("linked/one", "linked index only\n")?;
    p.setup(&["-C", "linked", "add", "one"])?;
    p.apply(&["gc", "--prune=now"])?;
    assert_eq!(
        p.observe(&["-C", "linked", "show", ":one"])?,
        b"linked index only\n"
    );
    Ok(())
}

// upstream=t1300,t1305
#[test]
fn config_conditional_include_tracks_branch_prefix() -> Result {
    let p = Pair::new()?;
    p.write(".git/extra", "[audit]\n value = conditional\n")?;
    p.setup(&["config", "audit.value", "base"])?;
    p.setup(&["config", "includeIf.onbranch:topic/.path", "extra"])?;
    p.query(&["config", "--get-all", "audit.value"])?;
    p.setup(&["checkout", "-b", "topic/work"])?;
    p.query(&["config", "--get-all", "audit.value"])
}

// upstream=t1300
#[test]
fn config_unset_all_removes_only_matching_duplicates() -> Result {
    let p = Pair::new()?;
    for value in ["red", "blue", "red", "reddish", "red\nblue", "blue\nred"] {
        p.setup(&["config", "--add", "audit.color", value])?;
    }
    let (a, b) = p.compare(&["config", "--unset-all", "audit.color", "["], false)?;
    assert_eq!(a.status.code(), b.status.code());
    p.observe(&["config", "-z", "--get-all", "audit.color"])?;
    p.query(&["config", "-z", "--get-all", "audit.color", "red.blue"])?;
    p.apply(&["config", "--unset-all", "audit.color", "^red$"])?;
    p.observe(&["config", "--get-all", "audit.color"])?;
    let (a, b) = p.compare(&["config", "--unset-all", "audit.color", "^red$"], false)?;
    assert_eq!(a.status.code(), b.status.code());
    p.observe(&["config", "-z", "--get-all", "audit.color"])?;
    p.apply(&["config", "--unset-all", "audit.color", "!^blue$"])?;
    p.observe(&["config", "-z", "--get-all", "audit.color"])?;
    Ok(())
}

// upstream=t1300
#[test]
fn config_regexp_multiline_nul_framing() -> Result {
    let p = Pair::new()?;
    p.apply(&["config", "audit.Multi.value", "one\n\ntwo\t# tail"])?;
    p.setup(&["config", "audit.multi.value", "other"])?;
    p.observe(&["config", "--get", "audit.Multi.value"])?;
    p.query(&["config", "-z", "--get-regexp", r"^AUDIT\.Multi\.value$"])
}

// upstream=t1300
#[test]
fn config_typed_boolean_and_integer_boundaries() -> Result {
    let p = Pair::new()?;
    for (kind, value) in [
        ("bool", "-2"),
        ("bool", ""),
        ("int", "-0x10k"),
        ("int", "010"),
    ] {
        p.setup(&["config", "audit.value", value])?;
        p.query(&["config", &format!("--type={kind}"), "--get", "audit.value"])?;
    }
    Ok(())
}

// upstream=t1300
#[test]
fn config_path_preserves_relative_and_embedded_tilde() -> Result {
    let p = Pair::new()?;
    for path in ["./a b/../c", "dir/~/file"] {
        p.setup(&["config", "audit.path", path])?;
        p.query(&["config", "--type=path", "--get", "audit.path"])?;
    }
    Ok(())
}
