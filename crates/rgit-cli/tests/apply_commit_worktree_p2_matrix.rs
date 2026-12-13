//! PWR-708. Independent Git CLI oracles for patch mail and worktree porcelain.
//! Git seeds two isolated repositories and reads both sides after publication.
use crate::{
    checkout_index_refs_geometric::{native, stream},
    support::{Result, git, git_command},
};
use std::{fs, path::Path, process::Output};
use tempfile::{TempDir, tempdir};

struct Pair(TempDir, TempDir);

impl Pair {
    fn new() -> Result<Self> {
        Self::init("sha1", "files")
    }

    fn init(hash: &str, refs: &str) -> Result<Self> {
        let p = Self(tempdir()?, tempdir()?);
        p.seed(&[
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ])?;
        p.seed(&["config", "core.autocrlf", "false"])?;
        p.write("note", b"first\n")?;
        p.write("dir/entry", b"anchor\n")?;
        p.commit("initial")?;
        Ok(p)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> Result {
        for root in self.roots() {
            let path = root.join(name);
            fs::create_dir_all(path.parent().ok_or("missing parent")?)?;
            fs::write(path, &data)?;
        }
        Ok(())
    }

    fn seed(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }

    fn commit(&self, title: &str) -> Result {
        self.seed(&["add", "-A"])?;
        self.seed(&["commit", "-qm", title])
    }

    fn oracle(&self, args: &[&str]) -> Result<Vec<u8>> {
        Ok(git(self.0.path(), args)?.stdout)
    }

    fn invoke(&self, args: &[&str], input: &[u8], code: i32) -> Result<[Output; 2]> {
        let [a, b] = self.roots();
        let mut commands = [git_command(a), native(b)];
        for cmd in &mut commands {
            cmd.env("LC_ALL", "C")
                .env("GIT_EDITOR", ":")
                .env("GIT_AUTHOR_NAME", "Kai")
                .env("GIT_AUTHOR_EMAIL", "kai@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-02-03T12:34:56+02:00");
        }
        let [left, right] = commands;
        let results = [stream(left, args, input)?, stream(right, args, input)?];
        for output in &results {
            assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
        }
        Ok(results)
    }

    fn compare(&self, args: &[&str]) -> Result {
        let [want, got] = self.invoke(args, b"", 0)?;
        same(args, &want.stdout, &got.stdout);
        Ok(())
    }

    fn state(&self) -> Result {
        for args in [
            &["cat-file", "commit", "HEAD"][..],
            &["ls-files", "--stage", "-z"],
            &["status", "--porcelain=v2", "--ignored", "-z", "-uall"],
            &["diff", "--binary"],
        ] {
            same(args, &self.oracle(args)?, &git(self.1.path(), args)?.stdout);
        }
        for root in self.roots() {
            assert!(!root.join(".git/index.lock").exists());
            assert!(!root.join(".git/rgit-apply").exists());
        }
        Ok(())
    }

    fn run(&self, args: &[&str], data: &[u8], code: i32) -> Result {
        self.invoke(args, data, code)?;
        self.state()
    }

    fn patch(&self, args: &[&str], data: &[u8], code: i32) -> Result {
        let [want, got] = self.invoke(args, data, code)?;
        same(args, &want.stdout, &got.stdout);
        self.state()
    }

    fn changes(&self) -> Result<Vec<u8>> {
        let patch = self.oracle(&["diff", "--binary", "--full-index"])?;
        assert!(!patch.is_empty());
        self.seed(&["reset", "--hard", "HEAD"])?;
        Ok(patch)
    }
}

fn same(args: &[&str], want: &[u8], got: &[u8]) {
    assert!(
        want == got,
        "{args:?}\ngit  {:?}\nrgit {:?}",
        String::from_utf8_lossy(want),
        String::from_utf8_lossy(got)
    );
}

// upstream=t4101
#[test]
fn empty_files_and_missing_final_newline() -> Result {
    let p = Pair::new()?;
    p.patch(&["apply", "--allow-empty"], b"", 0)?;
    p.patch(&["apply"], b"", 128)?;
    p.write("note", b"without newline")?;
    p.write("empty", b"")?;
    p.seed(&["add", "-N", "empty"])?;
    let patch = p.changes()?;
    p.patch(&["apply", "--index"], &patch, 0)?;
    p.patch(&["apply", "--index", "-R"], &patch, 0)
}

// upstream=t4104
#[test]
fn boundary_context_and_rejected_hunk() -> Result {
    let p = Pair::new()?;
    let patch = b"diff --git a/note b/note\n--- a/note\n+++ b/note\n\
                  @@ -1 +1 @@\n-first\n+accepted\n\
                  @@ -8 +8 @@\n-absent\n+refused\n";
    p.patch(&["apply", "--check"], patch, 1)?;
    p.patch(&["apply", "--reject"], patch, 1)?;
    let [a, b] = p.roots();
    assert_eq!(fs::read(a.join("note.rej"))?, fs::read(b.join("note.rej"))?);
    Ok(())
}

// upstream=t4105
#[test]
fn offset_context_and_three_way() -> Result {
    let p = Pair::new()?;
    p.write("note", "a\nb\nc\nd\ne\nf\ng\nh\n")?;
    p.commit("lines")?;
    p.write("note", "a\nb\nc\nd\ne\nf\ng\nincoming\n")?;
    let diff = p.changes()?;
    p.write("note", "local\na\nb\nc\nd\ne\nf\ng\nh\n")?;
    p.patch(&["apply", "--check"], &diff, 0)?;
    p.write("note", "a\nb\nc\nd\nlocal\nf\ng\nh\n")?;
    p.commit("overlap context")?;
    p.patch(&["apply", "--3way"], &diff, 0)?;
    p.seed(&["reset", "--hard", "HEAD"])?;
    p.write("note", "a\nb\nc\nd\ne\nf\ng\nconflict\n")?;
    p.commit("overlap edit")?;
    p.patch(&["apply", "--3way"], &diff, 1)
}

// upstream=t4111
#[test]
fn subdirectory_reports_and_application_agree() -> Result {
    let p = Pair::new()?;
    p.write("dir/entry", "inside\n")?;
    p.write("note", "outside\n")?;
    let patch = p.changes()?;
    p.patch(&["-C", "dir", "apply", "--numstat"], &patch, 0)?;
    p.patch(&["-C", "dir", "apply", "--index"], &patch, 0)
}

// upstream=t4116
#[test]
fn reverse_binary_in_both_object_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::init(hash, "files")?;
        p.write("note", b"\0before\xff")?;
        p.commit("binary")?;
        p.write("note", b"\0after\x80")?;
        let patch = p.changes()?;
        p.patch(&["apply", "--cached"], &patch, 0)?;
        p.patch(&["apply", "--cached", "--reverse"], &patch, 0)?;
    }
    Ok(())
}

// upstream=t4127
#[test]
fn repeated_path_uses_intermediate_image() -> Result {
    let p = Pair::new()?;
    let patch = b"--- a/note\n+++ b/note\n@@ -1 +1 @@\n-first\n+second\n\
                  --- a/note\n+++ b/note\n@@ -1 +1 @@\n-second\n+last\n";
    p.patch(&["apply", "--index"], patch, 0)
}

#[cfg(unix)]
#[test]
fn symlink_patch_updates_link_bytes_only() -> Result {
    use std::os::unix::fs::symlink;
    let p = Pair::new()?;
    for root in p.roots() {
        symlink("note", root.join("alias"))?;
    }
    p.commit("link")?;
    for root in p.roots() {
        fs::remove_file(root.join("alias"))?;
        symlink("dir/entry", root.join("alias"))?;
    }
    let patch = p.changes()?;
    p.patch(&["apply", "--index"], &patch, 0)?;
    for root in p.roots() {
        assert_eq!(fs::read_link(root.join("alias"))?, Path::new("dir/entry"));
    }
    Ok(())
}

const MOVE: &[u8] = b"diff --git a/note b/dir/entry\nsimilarity index 100%\n\
                      rename from note\nrename to dir/entry\n";
const BACK: &[u8] = b"diff --git a/dir/entry b/note\nsimilarity index 100%\n\
                      rename from dir/entry\nrename to note\n";

// upstream=t4130
#[test]
fn crossing_renames_read_original_images() -> Result {
    let p = Pair::new()?;
    p.patch(&["apply", "--index"], MOVE, 1)?;
    let patch = [MOVE, BACK].concat();
    p.patch(&["apply", "--index"], &patch, 0)?;
    p.patch(&["apply", "--index", "-R"], &patch, 0)
}

#[cfg(debug_assertions)]
#[test]
fn crossing_renames_recover_once_at_each_publication_boundary() -> Result {
    let patch = [MOVE, BACK].concat();
    for cut in [
        "apply.journal-published",
        "apply.worktree-published",
        "apply.index-published",
    ] {
        let p = Pair::new()?;
        let [a, b] = p.roots();
        p.write(".git/swap", &patch)?;
        let args = ["apply", "--index", ".git/swap"];
        git(a, &args)?;
        let mut interrupted = native(b);
        interrupted.env("RGIT_FAILPOINT", format!("{cut}:error"));
        let failed = interrupted.args(args).output()?;
        assert_eq!(failed.status.code(), Some(128), "{cut} {failed:?}");
        assert!(b.join(".git/rgit-apply").is_file());
        // Re-submitting the swap must finish the prepared transaction.
        // Executing it a second time would restore the original names.
        let retry = native(b).args(args).output()?;
        assert!(retry.status.success(), "{cut} {retry:?}");
        p.state()?;
    }
    Ok(())
}

// upstream=t4138
#[test]
fn whitespace_rules_fix_added_lines() -> Result {
    let p = Pair::new()?;
    p.seed(&[
        "config",
        "core.whitespace",
        "tab-in-indent,-space-before-tab,tabwidth=4",
    ])?;
    let patch = b"--- a/note\n+++ b/note\n@@ -1 +1,2 @@\n first\n+\tword  \n";
    p.patch(&["apply", "--whitespace=error"], patch, 128)?;
    p.patch(&["apply", "--whitespace=fix", "--index"], patch, 0)
}

fn series() -> Result<Pair> {
    let p = Pair::new()?;
    p.write("note", "v2\n")?;
    p.commit("[tools] keep punctuation!\n\nFirst body.")?;
    p.write("note", "v3\n")?;
    p.commit("café and tea")?;
    Ok(p)
}

// upstream=t4021
#[test]
fn numbered_subjects_and_rerolls() -> Result {
    let p = series()?;
    for opts in [
        &["--numbered", "--subject-prefix=RFC", "-1"][..],
        &["--no-numbered", "-2"],
        &["-v3", "-2"],
    ] {
        let mut args = vec!["format-patch", "--stdout", "--no-signature"];
        args.extend_from_slice(opts);
        p.compare(&args)?;
    }
    Ok(())
}

// upstream=t4028
#[test]
fn encoded_subject_and_reply_headers() -> Result {
    let p = series()?;
    p.compare(&[
        "format-patch",
        "--stdout",
        "--no-signature",
        "--no-stat",
        "--in-reply-to=topic@example.invalid",
        "-1",
    ])
}

// upstream=t4152
#[test]
fn am_decodes_subject_and_preserves_author() -> Result {
    let p = series()?;
    let mail = p.oracle(&[
        "format-patch",
        "--stdout",
        "--subject-prefix=PATCH v2",
        "-2",
    ])?;
    p.seed(&["reset", "--hard", "HEAD~2"])?;
    p.run(&["am", "-"], &mail, 0)?;
    p.seed(&["fsck", "--strict"])?;
    Ok(())
}

// upstream=t7507
#[test]
fn verbose_commit_excludes_diff_from_message() -> Result {
    let p = Pair::new()?;
    p.write("note", "staged\n")?;
    p.seed(&["add", "note"])?;
    p.write("note", "unstaged\n")?;
    p.run(&["commit", "-vv", "-e", "-m", "describe"], b"", 0)?;
    p.run(
        &[
            "commit",
            "-v",
            "-a",
            "--cleanup=strip",
            "-m",
            "  title  \n# remove\n\nbody  ",
        ],
        b"",
        0,
    )
}

// upstream=t7509
#[test]
fn reedit_reuses_author_unless_reset() -> Result {
    let p = Pair::new()?;
    p.run(&["commit", "--allow-empty", "-c", "HEAD"], b"", 0)?;
    p.run(
        &["commit", "--allow-empty", "-C", "HEAD", "--reset-author"],
        b"",
        0,
    )?;
    for mode in ["whitespace", "strip", "verbatim", "scissors"] {
        p.run(
            &[
                "commit",
                "--allow-empty",
                &format!("--cleanup={mode}"),
                "-F",
                "-",
            ],
            b"\n subject   \n# memo\n\n\nbody\t\n",
            0,
        )?;
    }
    Ok(())
}

// upstream=t7521
#[test]
fn ignored_files_in_mixed_directories() -> Result {
    let p = Pair::new()?;
    p.write(".gitignore", "*.log\ncache/\n")?;
    p.commit("ignore")?;
    for path in [
        "cache/data",
        "build/child.log",
        "build/open",
        "only/log.log",
        "dir/error.log",
    ] {
        p.write(path, "bytes")?;
    }
    for mode in ["traditional", "matching", "no"] {
        for files in ["normal", "all"] {
            p.compare(&[
                "status",
                "--porcelain=v1",
                &format!("--ignored={mode}"),
                &format!("--untracked-files={files}"),
                "-z",
            ])?;
        }
    }
    p.run(
        &["commit", "--allow-empty", "--no-status", "-c", "HEAD"],
        b"",
        0,
    )
}

// upstream=t2203
#[test]
fn intent_and_partial_staging() -> Result {
    let p = Pair::new()?;
    p.write("dir/future", "pending\n")?;
    p.write("other", "defer\n")?;
    p.run(&["add", "-N", "dir/future", "other"], b"", 0)?;
    p.compare(&["status", "--porcelain=v2", "-z"])?;
    p.run(&["add", "-p", "dir/future"], b"y\n", 0)
}

// upstream=t2205
#[test]
fn add_pathspecs_respect_exclusions_and_literal_names() -> Result {
    let p = Pair::new()?;
    for name in ["dir/one.txt", "dir/two.txt", "dir/[draft]"] {
        p.write(name, name)?;
    }
    p.run(
        &["add", "--", ":(glob)dir/*.txt", ":(exclude)dir/two.txt"],
        b"",
        0,
    )?;
    p.run(&["add", "--", ":(literal)dir/[draft]"], b"", 0)?;
    p.run(
        &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
        b"dir/two.txt\0",
        0,
    )
}

// upstream=t3702
#[test]
fn interactive_update_revert_and_patch() -> Result {
    let p = Pair::new()?;
    p.run(&["add", "-p"], b"", 0)?;
    p.write("note", "selected\n")?;
    p.write("dir/entry", "untouched\n")?;
    p.run(&["add", "-i", "note"], b"u\n1\n\nq\n", 0)?;
    p.run(&["add", "--interactive"], b"r\n1\n\nq\n", 0)?;
    p.run(&["add", "-i"], b"p\n2\n\ny\nq\n", 0)?;
    p.run(&["add", "-p"], b"n\n", 0)?;
    p.write("new [item]", "added\n")?;
    p.write("new i", "leave\n")?;
    p.run(&["add", "-i"], b"a\n1-2 -2\n\nq\n", 0)
}

// upstream=t7101
#[test]
fn reset_modes_preserve_unrelated_edits() -> Result {
    for mode in ["--soft", "--mixed", "--hard", "--keep"] {
        let p = Pair::init("sha256", "reftable")?;
        p.write("note", "new\n")?;
        p.write("added", "staged\n")?;
        p.commit("tip")?;
        p.write("dir/entry", "local\n")?;
        p.run(&["reset", mode, "HEAD~"], b"", 0)?;
        same(
            &[mode],
            &p.oracle(&["rev-parse", "ORIG_HEAD"])?,
            &git(p.1.path(), &["rev-parse", "ORIG_HEAD"])?.stdout,
        );
    }
    let p = series()?;
    p.write("note", "protected\n")?;
    p.run(&["reset", "--keep", "HEAD~"], b"", 128)
}

// upstream=t7105
#[test]
fn reset_patch_and_pathspec_leave_worktree_intact() -> Result {
    let p = Pair::new()?;
    p.write("note", "new\n")?;
    p.write("dir/entry", "local\n")?;
    p.seed(&["add", "-A"])?;
    p.run(&["reset", "-p", "--", "note"], b"y\n", 0)?;
    p.run(&["reset", "HEAD", "--", ":(glob)dir/*"], b"", 0)
}

// upstream=t7511
#[test]
fn status_porcelain_handles_staged_and_untracked() -> Result {
    let p = Pair::new()?;
    p.write("note", "staged\n")?;
    p.seed(&["add", "note"])?;
    p.write("note", "local\n")?;
    p.write("dir/untracked/sub file", "more")?;
    for format in ["--porcelain", "--porcelain=v2"] {
        for files in ["-uno", "-unormal", "-uall"] {
            p.compare(&["status", format, "-z", "-b", files])?;
        }
    }
    Ok(())
}

// upstream=t7525
#[test]
fn status_rename_detection_and_threshold() -> Result {
    let p = Pair::new()?;
    p.write("note", "one\ntwo\nthree\nfour\n")?;
    p.commit("several lines")?;
    p.seed(&["mv", "note", "dir/moved"])?;
    p.write("dir/moved", "one\ntwo\nthree\nfive\n")?;
    p.seed(&["add", "dir/moved"])?;
    p.seed(&["config", "status.renames", "false"])?;
    for option in ["--no-renames", "--renames", "--find-renames=90%", "-M50%"] {
        p.compare(&["status", "--porcelain=v2", "-z", option])?;
    }
    Ok(())
}

// upstream=t7301
#[test]
fn clean_exclusions_and_interactive_selection() -> Result {
    let p = Pair::new()?;
    p.write(".gitignore", "*.tmp\n")?;
    p.commit("rules")?;
    for name in ["a", "b", "keep", "dir/cache.tmp", "extra/deep"] {
        p.write(name, "discard")?;
    }
    p.compare(&["clean", "-ndX"])?;
    p.compare(&["clean", "-ndx", "-e", "keep"])?;
    p.run(&["clean", "-i"], b"q\n", 0)?;
    p.run(&["clean", "-i"], b"3\n1\n\n", 0)?;
    p.run(&["clean", "-i"], b"3\n1\n\n1\n", 0)?;
    p.run(&["clean", "-i"], b"2\nk*\n\n1\n", 0)?;
    p.write("again", "discard")?;
    p.run(&["clean", "-i"], b"4\ny\nn\n", 0)?;
    p.compare(&["clean", "-fdx", "-e", "keep"])?;
    p.state()
}

// Test interference while the removal prompt is open, without sleeps.
#[test]
fn clean_revalidates_candidates_and_index_after_prompt() -> Result {
    use rgit_core::{
        Repository,
        maintenance::{CleanMode, CleanOptions},
    };
    let p = Pair::new()?;
    let root = p.1.path();
    let repo = Repository::discover(root)?;
    let path = root.join("candidate");
    let opts = CleanOptions {
        mode: CleanMode::Remove,
        directories: false,
        include_ignored: false,
        only_ignored: false,
    };
    for stage in [false, true] {
        fs::write(&path, "old")?;
        let result = repo.clean_selected(b"", opts, &[], |entries| {
            assert_eq!(entries, &[b"candidate".to_vec()]);
            if stage {
                let output = git_command(root).args(["add", "candidate"]).output()?;
                assert!(output.status.success());
            } else {
                fs::write(&path, "new work")?;
            }
            Ok(vec![true])
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read(&path)?,
            if stage {
                b"old".as_slice()
            } else {
                b"new work"
            }
        );
        assert!(!root.join(".git/index.lock").exists());
    }
    Ok(())
}
