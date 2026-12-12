//! PWR-658. Independent fixtures derived from the clean-room t4xxx catalog.
//! Compare two repositories, including the resulting index as read by Git.
use crate::support::{Result, git, git_command};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Pair([TempDir; 2]);

impl Pair {
    fn init(hash: &str, backend: &str, data: &[u8]) -> Result<Self> {
        let pair = Self([tempfile::tempdir()?, tempfile::tempdir()?]);
        for root in pair.roots() {
            git(
                root,
                &[
                    "init",
                    "-b",
                    "main",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={backend}"),
                ],
            )?;
            git(root, &["config", "core.autocrlf", "false"])?;
            fs::write(root.join("f"), data)?;
            git(root, &["add", "f"])?;
            git(root, &["commit", "-m", "base"])?;
        }
        Ok(pair)
    }

    fn text(data: &[u8]) -> Result<Self> {
        Self::init("sha1", "files", data)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0[0].path(), self.0[1].path()]
    }

    fn compare(&self, args: &[&str]) -> Result {
        let [a, b] = self.roots();
        assert_eq!(git(a, args)?.stdout, git(b, args)?.stdout, "{args:?}");
        Ok(())
    }

    fn files(&self, paths: &[&str]) -> Result {
        let [a, b] = self.roots();
        for path in paths {
            let read = |root: &Path| -> Result<Option<Vec<u8>>> {
                let file = root.join(path);
                if file.try_exists()? {
                    Ok(Some(fs::read(file)?))
                } else {
                    Ok(None)
                }
            };
            assert_eq!(read(a)?, read(b)?, "{path}");
        }
        self.compare(&["ls-files", "--stage", "-z"])?;
        self.compare(&["status", "--porcelain=v1", "-z"])
    }

    fn run(&self, args: &[&str], code: i32) -> Result<[Output; 2]> {
        let [a, b] = self.roots();
        let expected = git_command(a).env("LC_ALL", "C").args(args).output()?;
        let actual = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(b)
            .env("GIT_CONFIG_GLOBAL", b.join("no-global-config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .args(args)
            .output()?;
        for output in [&expected, &actual] {
            assert_eq!(
                output.status.code(),
                Some(code),
                "{args:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok([expected, actual])
    }

    fn apply(&self, patch: &[u8], flags: &[&str], code: i32) -> Result<[Output; 2]> {
        for root in self.roots() {
            fs::write(root.join(".git/input"), patch)?;
        }
        let mut args = vec!["apply"];
        args.extend_from_slice(flags);
        args.push(".git/input");
        let outputs = self.run(&args, code)?;
        assert_eq!(outputs[0].stdout, outputs[1].stdout, "{args:?}");
        for root in self.roots() {
            assert!(!root.join(".git/index.lock").exists());
            assert!(!root.join(".git/rgit-apply").exists());
        }
        Ok(outputs)
    }
}

const CREATE:&[u8]=b"diff --git a/item b/item\nnew file mode 100644\n--- /dev/null\n+++ b/item\n@@ -0,0 +1 @@\n+created\n";
const EDIT: &[u8] = b"--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n";

// upstream=t4100
#[test]
fn reports_are_ordered_and_read_only() -> Result {
    let pair = Pair::text(b"old\n")?;
    let patch = [CREATE, EDIT].concat();
    for flags in [
        &["--stat", "--summary", "--numstat"][..],
        &["--summary"],
        &["--numstat"],
    ] {
        pair.apply(&patch, flags, 0)?;
    }
    pair.apply(
        b"--- a/f\n+++ b/f\n@@ -1,8 +1,7 @@\n-old\n+new\n",
        &["--stat", "--recount"],
        0,
    )?;
    pair.apply(b"diff --git a/dir/foo b/dir/bar\nsimilarity index 100%\nrename from dir/foo\nrename to dir/bar\n",&["--stat","--summary"],0)?;
    pair.files(&["f", "item"])
}

// upstream=t4103
#[test]
fn binary_forward_reverse_and_preimage() -> Result {
    for hash in ["sha1", "sha256"] {
        let base = (0..=255u8).collect::<Vec<_>>().repeat(16);
        let pair = Pair::init(hash, "files", &base)?;
        let root = pair.roots()[0];
        let mut next = base.clone();
        next[100..104].copy_from_slice(b"edit");
        fs::write(root.join("f"), &next)?;
        let patch = git(root, &["diff", "--binary"])?.stdout;
        assert!(patch.windows(6).any(|w| w == b"delta "));
        fs::write(root.join("f"), &base)?;
        // Git's --index preflight also checks cached stat data.
        git(root, &["update-index", "--refresh"])?;
        pair.apply(&patch, &["--stat", "--numstat"], 0)?;
        pair.apply(
            &patch,
            &["--allow-binary-replacement", "--check", "--index"],
            0,
        )?;
        pair.apply(&patch, &["--binary", "--index"], 0)?;
        pair.files(&["f"])?;
        pair.apply(&patch, &["--index", "-R"], 0)?;
        pair.files(&["f"])?;
        for root in pair.roots() {
            fs::write(root.join("f"), b"wrong\0")?;
        }
        pair.apply(&patch, &["--check"], 1)?;
        pair.files(&["f"])?;
    }
    Ok(())
}

// upstream=t4107
#[test]
fn fuzzy_context_keeps_local_spacing() -> Result {
    let pair = Pair::text(b"a\tb\nold\n")?;
    let patch = b"--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a  b\n-old\n+new\n";
    pair.apply(patch, &["--check"], 1)?;
    pair.apply(patch, &["--ignore-whitespace", "--index"], 0)?;
    pair.files(&["f"])?;
    pair.apply(patch, &["--ignore-space-change", "--index", "-R"], 0)?;
    for root in pair.roots() {
        git(root, &["config", "apply.ignoreWhitespace", "change"])?;
    }
    pair.apply(patch, &["--no-ignore-whitespace", "--check"], 1)?;
    pair.apply(patch, &[], 0)?;
    pair.files(&["f"])
}

// upstream=t4113
#[test]
fn endings_and_eof_anchor() -> Result {
    let pair = Pair::text(b"old\nextra\n")?;
    pair.apply(EDIT, &["--index"], 1)?;
    pair.files(&["f"])?;
    let pair = Pair::text(b"old")?;
    let patch = b"--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n";
    pair.apply(patch, &["--index"], 0)?;
    pair.files(&["f"])?;
    pair.apply(patch, &["--index", "-R"], 0)?;
    pair.files(&["f"])?;
    pair.apply(EDIT, &["--index", "--inaccurate-eof"], 0)?;
    pair.files(&["f"])
}

// upstream=t4114
#[cfg(unix)]
#[test]
fn type_change_round_trip() -> Result {
    let pair = Pair::text(b"old\n")?;
    let root = pair.roots()[0];
    fs::remove_file(root.join("f"))?;
    std::os::unix::fs::symlink("dest", root.join("f"))?;
    let patch = git(root, &["diff"])?.stdout;
    git(root, &["restore", "f"])?;
    pair.apply(&patch, &["--index"], 0)?;
    for root in pair.roots() {
        assert_eq!(fs::read_link(root.join("f"))?, Path::new("dest"));
    }
    pair.compare(&["ls-files", "--stage"])?;
    pair.apply(&patch, &["-R", "--index"], 0)?;
    pair.files(&["f"])
}

// upstream=t4115
#[cfg(unix)]
#[test]
fn symbolic_parent_is_never_followed() -> Result {
    let pair = Pair::text(b"old\n")?;
    let outside = tempfile::tempdir()?;
    for root in pair.roots() {
        std::os::unix::fs::symlink(outside.path(), root.join("link"))?;
    }
    let [a, b] = pair.roots();
    for root in [a, b] {
        fs::write(
            root.join(".git/input"),
            b"--- /dev/null\n+++ b/link/item\n@@ -0,0 +1 @@\n+blocked\n",
        )?;
    }
    // A symbolic ancestor is a hard path-policy refusal in rgit (ADR-0004).
    let args = ["apply", ".git/input"];
    assert_eq!(git_command(a).args(args).output()?.status.code(), Some(1));
    assert_eq!(crate::support::rgit(b, &args)?.status.code(), Some(128));
    assert!(!b.join(".git/rgit-apply").exists());
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    pair.files(&["f"])
}

// upstream=t4117
#[test]
fn rejects_publish_only_matching_hunks_and_sidecar() -> Result {
    let pair = Pair::text(b"a\nb\nc\nd\ne\nf\ng\n")?;
    pair.apply(PARTIAL, &["--reject", "--3way"], 128)?;
    pair.apply(PARTIAL, &["--reject", "--index"], 1)?;
    pair.files(&["f", "f.rej"])?;
    let cached = Pair::text(b"a\nb\nc\nd\ne\nf\ng\n")?;
    cached.apply(PARTIAL, &["--reject", "--cached"], 1)?;
    cached.files(&["f", "f.rej"])
}

const PARTIAL: &[u8] =
    b"--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -6,2 +6,2 @@\n f\n-bad\n+B\n";

#[test]
#[cfg(debug_assertions)]
fn rejected_hunks_and_intent_survive_journal_recovery() -> Result {
    for (flags, patch, code) in [
        (&["--reject", "--index"][..], PARTIAL, 1),
        (&["-N"], CREATE, 0),
    ] {
        for cut in [
            "apply.journal-published",
            "apply.worktree-published",
            "apply.index-published",
        ] {
            let pair = Pair::text(b"a\nb\nc\nd\ne\nf\ng\n")?;
            let [a, b] = pair.roots();
            for root in [a, b] {
                fs::write(root.join(".git/input"), patch)?;
            }
            let expected = git_command(a)
                .arg("apply")
                .args(flags)
                .arg(".git/input")
                .output()?;
            assert_eq!(expected.status.code(), Some(code));
            let interrupted = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .current_dir(b)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", b.join("no-global-config"))
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .arg("apply")
                .args(flags)
                .arg(".git/input")
                .output()?;
            assert_eq!(interrupted.status.code(), Some(128), "{cut}");
            assert!(b.join(".git/rgit-apply").is_file(), "{cut}");
            let recovered = crate::support::rgit(b, &["apply"])?;
            assert!(
                recovered.status.success(),
                "{cut}: {}",
                String::from_utf8_lossy(&recovered.stderr)
            );
            assert!(!b.join(".git/rgit-apply").exists());
            pair.files(&["f", "f.rej", "item"])?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn reject_destination_link_refuses_the_whole_plan() -> Result {
    let pair = Pair::text(b"a\nb\nc\nd\ne\nf\ng\n")?;
    let [a, b] = pair.roots();
    fs::write(a.join("sentinel"), b"safe")?;
    std::os::unix::fs::symlink(a.join("sentinel"), b.join("f.rej"))?;
    fs::write(b.join(".git/input"), PARTIAL)?;
    let before = fs::read(b.join(".git/index"))?;
    let result = crate::support::rgit(b, &["apply", "--reject", "--index", ".git/input"])?;
    assert_eq!(result.status.code(), Some(128));
    assert_eq!(fs::read(b.join(".git/index"))?, before);
    assert_eq!(fs::read(b.join("f"))?, fs::read(a.join("f"))?);
    assert_eq!(fs::read(a.join("sentinel"))?, b"safe");
    assert!(b.join("f.rej").is_symlink());
    Ok(())
}

// upstream=t4119
#[test]
fn config_and_whitespace_overrides() -> Result {
    let pair = Pair::text(b"old\n")?;
    for root in pair.roots() {
        git(root, &["config", "apply.whitespace", "error"])?;
    }
    let patch = b"--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new  \n";
    for (flags, code) in [
        (vec![], 128),
        (vec!["--whitespace=nowarn", "--check"], 0),
        (vec!["--whitespace=warn", "--check"], 0),
        (vec!["--whitespace=fix"], 0),
    ] {
        let [a, b] = pair.apply(patch, &flags, code)?;
        assert_eq!(a.stderr, b.stderr);
        pair.files(&["f"])?;
    }
    Ok(())
}

// upstream=t4120
// upstream=t4128
#[test]
fn strip_precedes_directory() -> Result {
    let pair = Pair::text(b"old\n")?;
    pair.apply(CREATE, &["-p3", "--stat"], 128)?;
    pair.apply(
        b"--- /dev/null\n+++ b/src/item\n@@ -0,0 +1 @@\n+created\n",
        &["-p2", "--directory=dst/sub/", "--index"],
        0,
    )?;
    pair.apply(
        b"--- /dev/null\n+++ other\n@@ -0,0 +1 @@\n+created\n",
        &["-p0", "--directory", "dst"],
        0,
    )?;
    pair.files(&["dst/sub/item", "dst/other"])
}

// upstream=t4123
#[test]
fn shrinking_patch_with_late_mismatch_is_atomic() -> Result {
    let pair = Pair::text(b"a\nb\nc\nd\ne\nf\ng\n")?;
    pair.apply(
        b"--- a/f\n+++ b/f\n@@ -1,3 +1 @@\n-a\n-b\n c\n@@ -6,2 +4 @@\n f\n-missing\n",
        &["--index"],
        1,
    )?;
    pair.files(&["f"])
}

// upstream=t4124
#[test]
fn configured_whitespace_rules_and_cached_fix() -> Result {
    for (rule, content) in [
        ("tab-in-indent,tabwidth=4", "\tvalue"),
        ("indent-with-non-tab,tabwidth=4", "    value"),
        ("space-before-tab", " \tvalue"),
        ("-blank-at-eol", "value  "),
        ("blank-at-eof", "value\n+"),
    ] {
        let pair = Pair::text(b"old\n")?;
        for root in pair.roots() {
            git(root, &["config", "core.whitespace", rule])?;
        }
        let patch = format!(
            "--- a/f\n+++ b/f\n@@ -1 +1,{} @@\n-old\n+{content}\n",
            content.lines().count()
        );
        pair.apply(
            patch.as_bytes(),
            &["--check", "--whitespace=error"],
            if rule.starts_with('-') { 0 } else { 128 },
        )?;
        pair.apply(patch.as_bytes(), &["--cached", "--whitespace=fix"], 0)?;
        pair.files(&["f"])?;
    }
    Ok(())
}

// upstream=t4126
#[test]
fn empty_input_and_empty_file_are_distinct() -> Result {
    let pair = Pair::text(b"old\n")?;
    pair.apply(b"", &[], 128)?;
    pair.apply(b"", &["--allow-empty", "--check"], 0)?;
    let patch = b"diff --git a/empty b/empty\nnew file mode 100644\n";
    pair.apply(patch, &["--stat", "--summary", "--apply", "--index"], 0)?;
    pair.files(&["empty"])?;
    pair.apply(patch, &["-R", "--index"], 0)?;
    pair.files(&["empty"])
}

// upstream=t4129
#[cfg(unix)]
#[test]
fn mode_only_and_content_preserve_executable_bit() -> Result {
    use std::os::unix::fs::PermissionsExt;
    let pair = Pair::text(b"old\n")?;
    let patch = b"diff --git a/f b/f\nold mode 100644\nnew mode 100755\n";
    pair.apply(patch, &["--stat", "--summary"], 0)?;
    pair.apply(patch, &["--index"], 0)?;
    pair.apply(EDIT, &["--index"], 0)?;
    for root in pair.roots() {
        assert_ne!(
            fs::metadata(root.join("f"))?.permissions().mode() & 0o111,
            0
        );
    }
    pair.files(&["f"])?;
    pair.apply(patch, &["--reverse", "--index"], 0)?;
    pair.files(&["f"])
}

// upstream=t4132
#[test]
fn removal_requires_complete_preimage() -> Result {
    let pair = Pair::text(b"old\nextra\n")?;
    let patch=b"diff --git a/f b/f\ndeleted file mode 100644\n--- a/f\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n";
    pair.apply(patch, &["--index"], 1)?;
    pair.files(&["f"])?;
    let pair = Pair::text(b"old\n")?;
    pair.apply(patch, &["--index"], 0)?;
    pair.files(&["f"])
}

// upstream=t4133
#[test]
fn quoted_and_space_containing_names() -> Result {
    let pair = Pair::text(b"old\n")?;
    let patch=b"--- /dev/null\n+++ \"b/snow \\342\\230\\203.txt\"\n@@ -0,0 +1 @@\n+winter\n--- /dev/null\n+++ b/two words.txt\t\n@@ -0,0 +1 @@\n+space\n";
    pair.apply(patch, &["--numstat", "--stat", "--summary"], 0)?;
    pair.apply(patch, &["--index"], 0)?;
    pair.files(&["snow ☃.txt", "two words.txt"])
}

// upstream=t4136
#[test]
fn check_verifies_preimage_without_publication() -> Result {
    let pair = Pair::text(b"old\n")?;
    for root in pair.roots() {
        fs::copy(root.join(".git/index"), root.join(".git/before"))?;
    }
    pair.apply(EDIT, &["--check", "--index"], 0)?;
    pair.apply(EDIT, &["--check", "--reverse"], 1)?;
    for root in pair.roots() {
        assert_eq!(
            fs::read(root.join(".git/index"))?,
            fs::read(root.join(".git/before"))?
        );
        assert_eq!(fs::read(root.join("f"))?, b"old\n");
    }
    Ok(())
}

// upstream=t4139
#[test]
fn decoded_paths_cannot_escape() -> Result {
    let pair = Pair::text(b"old\n")?;
    for name in [r"\056git/item", r"sub/\056\056/item"] {
        let patch = format!("--- /dev/null\n+++ \"b/{name}\"\n@@ -0,0 +1 @@\n+blocked\n");
        pair.apply(patch.as_bytes(), &["--index"], 128)?;
        for root in pair.roots() {
            assert!(!root.join(".git/item").exists());
            assert!(!root.join("item").exists());
        }
    }
    pair.files(&["f"])
}

// upstream=t4140
#[test]
fn intent_only_marks_new_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        for flags in [
            &["-N"][..],
            &["--intent-to-add", "--index"],
            &["-N", "--cached"],
        ] {
            let pair = Pair::init(hash, "files", b"old\n")?;
            pair.apply(&[EDIT, CREATE].concat(), flags, 0)?;
            pair.files(&["item", "f"])?;
            pair.compare(&["diff", "--cached", "--raw"])?;
            pair.compare(&["diff", "--raw"])?;
        }
    }
    Ok(())
}

// upstream=t4141
#[test]
fn overflow_in_later_hunk_never_publishes() -> Result {
    let pair = Pair::text(b"old\n")?;
    for range in ["184467440737095516160", "1,4294967296"] {
        let tail = format!("--- a/f\n+++ b/f\n@@ -{range} +1 @@\n-old\n+new\n");
        pair.apply(&[CREATE, tail.as_bytes()].concat(), &["--index"], 128)?;
        pair.files(&["item", "f"])?;
    }
    Ok(())
}

// upstream=t4150
#[test]
fn stopped_series_abort_skip_and_continue() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        for resume in ["--abort", "--skip", "--continue"] {
            let pair = Pair::init(hash, backend, b"old\n")?;
            for root in pair.roots() {
                for (name, data) in [("first", "one"), ("f", "incoming"), ("last", "three")] {
                    fs::write(root.join(name), format!("{data}\n"))?;
                    git(root, &["add", name])?;
                    git(root, &["commit", "-m", data])?;
                }
                let mail = git(root, &["format-patch", "--stdout", "-3"])?.stdout;
                fs::write(root.join(".git/series"), mail)?;
                git(root, &["reset", "--hard", "HEAD~3"])?;
                fs::write(root.join("f"), b"local\n")?;
                git(root, &["commit", "-am", "diverge"])?;
            }
            pair.run(&["am", "--3way", ".git/series"], 128)?;
            pair.compare(&["ls-files", "-u"])?;
            pair.compare(&["rev-parse", "HEAD"])?;
            for root in pair.roots() {
                assert!(root.join(".git/rebase-apply/applying").exists());
                if resume == "--continue" {
                    fs::write(root.join("f"), b"resolved\n")?;
                    git(root, &["add", "f"])?;
                }
            }
            pair.run(&["am", resume], 0)?;
            for root in pair.roots() {
                assert!(!root.join(".git/rebase-apply").exists());
                git(root, &["fsck", "--strict"])?;
            }
            pair.compare(&["rev-parse", "HEAD"])?;
            pair.files(&["first", "f", "last"])?;
        }
    }
    Ok(())
}
