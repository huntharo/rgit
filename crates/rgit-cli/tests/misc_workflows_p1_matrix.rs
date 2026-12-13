//! PWR-700. Independent examples using Git for fixture generation, expected
//! output, and inspection of both repositories after a mutation.
use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

struct Pair([TempDir; 2]);

impl Pair {
    fn new() -> Result<Self> {
        Self::init("sha1", "files")
    }
    fn init(hash: &str, refs: &str) -> Result<Self> {
        let pair = Self([tempfile::tempdir()?, tempfile::tempdir()?]);
        pair.setup(&[
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ])?;
        pair.setup(&["config", "core.autocrlf", "false"])?;
        pair.write("story", b"first\nsecond\nthird\n")?;
        pair.commit("opening")?;
        Ok(pair)
    }
    fn roots(&self) -> [&Path; 2] {
        [self.0[0].path(), self.0[1].path()]
    }
    fn setup(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }
    fn write(&self, name: &str, data: &[u8]) -> Result {
        for root in self.roots() {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, data)?;
        }
        Ok(())
    }
    fn commit(&self, msg: &str) -> Result {
        self.setup(&["add", "-A"])?;
        self.setup(&["commit", "-m", msg])
    }
    fn inspect(&self, args: &[&str]) -> Result<Vec<u8>> {
        let [a, b] = self.roots();
        let expected = git(a, args)?.stdout;
        assert_eq!(git(b, args)?.stdout, expected, "Git inspection {args:?}");
        Ok(expected)
    }
    fn state(&self) -> Result {
        self.inspect(&["rev-parse", "HEAD"])?;
        self.inspect(&["ls-files", "--stage", "-z"])?;
        self.inspect(&["status", "--porcelain", "-z", "--ignored", "-uall"])?;
        self.inspect(&["diff", "--binary"])?;
        Ok(())
    }
    fn files(&self, names: &[&str]) -> Result {
        let [a, b] = self.roots();
        for name in names {
            assert_eq!(fs::read(a.join(name))?, fs::read(b.join(name))?, "{name}");
        }
        Ok(())
    }
    fn run(&self, args: &[&str], input: &[u8], code: i32) -> Result<[Output; 2]> {
        let [a, b] = self.roots();
        let mut candidate = Command::new(env!("CARGO_BIN_EXE_rgit"));
        candidate.current_dir(b);
        for (key, value) in git_command(b).get_envs() {
            if let Some(value) = value {
                candidate.env(key, value);
            } else {
                candidate.env_remove(key);
            }
        }
        let invoke = |mut cmd: Command| -> Result<Output> {
            cmd.env("LC_ALL", "C").env("TZ", "UTC").args(args);
            let out = if input.is_empty() {
                cmd.output()?
            } else {
                let mut child = cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                child
                    .stdin
                    .take()
                    .ok_or("missing stdin")?
                    .write_all(input)?;
                child.wait_with_output()?
            };
            assert_eq!(
                out.status.code(),
                Some(code),
                "{cmd:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out)
        };
        Ok([invoke(git_command(a))?, invoke(candidate)?])
    }
    fn exact(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        let [expected, actual] = self.run(args, input, 0)?;
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "{args:?}"
        );
        assert_eq!(actual.stdout, expected.stdout);
        Ok(expected.stdout)
    }
    fn same(&self, args: &[&str]) -> Result {
        self.exact(args, &[])?;
        Ok(())
    }
    fn series(&self) -> Result<Vec<u8>> {
        self.write("story", b"first\ncorrected\nthird\n")?;
        self.commit("revise story\n\nEditorial notes.")?;
        self.write("notes", b"follow up\n")?;
        self.commit("add notes")?;
        self.inspect(&["format-patch", "--no-signature", "--stdout", "-2"])
    }
    fn conflict() -> Result<Self> {
        let p = Self::new()?;
        let mail = p.series()?;
        p.setup(&["reset", "--hard", "HEAD~2"])?;
        p.write("story", b"first\nlocal\nthird\n")?;
        p.commit("local version")?;
        p.run(&["am", "-3"], &mail, 128)?;
        assert!(!p.inspect(&["ls-files", "-u"])?.is_empty());
        for root in p.roots() {
            assert!(root.join(".git/rebase-apply/applying").is_file());
        }
        Ok(p)
    }
    fn finished(&self) -> Result {
        for root in self.roots() {
            assert!(!root.join(".git/rebase-apply").exists());
        }
        self.state()
    }
}

// upstream=t4153
#[test]
fn continue_resumes_the_remaining_mail() -> Result {
    let p = Pair::conflict()?;
    p.write("story", b"combined\n")?;
    p.setup(&["add", "story"])?;
    p.run(&["am", "--continue"], &[], 0)?;
    p.files(&["story", "notes"])?;
    p.finished()
}

// upstream=t4252
#[test]
fn skip_conflict_keeps_the_next_patch() -> Result {
    let p = Pair::conflict()?;
    p.run(&["am", "--skip"], &[], 0)?;
    p.files(&["story", "notes"])?;
    p.finished()
}

// upstream=t4253
#[test]
fn abort_restores_the_pre_series_tree() -> Result {
    let p = Pair::conflict()?;
    p.run(&["am", "--abort"], &[], 0)?;
    p.files(&["story"])?;
    p.finished()
}

// upstream=t4254
#[test]
fn scissors_and_signoff_strip_the_cover_note() -> Result {
    let p = Pair::new()?;
    let mail = String::from_utf8(p.series()?)?.replace(
        "Editorial notes.",
        "Discard this\n---------------- >8 ----------------\nNew body.",
    );
    p.setup(&["reset", "--hard", "HEAD~2"])?;
    p.run(&["am", "--scissors", "-s"], mail.as_bytes(), 0)?;
    let log = String::from_utf8(p.inspect(&["log", "-2", "--format=%B"])?)?;
    assert!(
        log.contains("New body.") && log.contains("Signed-off-by:") && !log.contains("Discard")
    );
    p.finished()
}

// upstream=t4257
#[test]
fn whitespace_fix_applies_only_to_additions() -> Result {
    let p = Pair::new()?;
    p.write("story", b"first\nsecond  \t\nthird\n")?;
    p.commit("introduce spaces")?;
    let mail = p.inspect(&["format-patch", "--stdout", "-1"])?;
    p.setup(&["reset", "--hard", "HEAD~"])?;
    p.run(&["am", "--whitespace=error"], &mail, 128)?;
    p.run(&["am", "--abort"], &[], 0)?;
    p.finished()?;
    p.run(&["am", "--whitespace=fix"], &mail, 0)?;
    p.files(&["story"])?;
    p.finished()
}

// upstream=t4258
#[test]
fn crlf_mailbox_split_and_replay() -> Result {
    let p = Pair::init("sha256", "reftable")?;
    let mail = String::from_utf8(p.series()?)?.replace('\n', "\r\n");
    p.setup(&["reset", "--hard", "HEAD~2"])?;
    p.run(&["am"], mail.as_bytes(), 0)?;
    p.files(&["story", "notes"])?;
    p.finished()
}

// upstream=t4014
#[test]
fn numbered_series_and_stable_patch_ids() -> Result {
    let p = Pair::new()?;
    p.series()?;
    let mail = p.exact(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--numbered",
            "--signature=Reviewer",
        ],
        &[],
    )?;
    // A file creation also needs a full-width null preimage ID.
    p.setup(&["config", "core.abbrev", "no"])?;
    p.same(&["format-patch", "--stdout", "-1", "--no-signature"])?;
    let ids = p.exact(&["patch-id", "--stable"], &mail)?;
    assert_eq!(ids.iter().filter(|&&b| b == b'\n').count(), 2);
    Ok(())
}

// upstream=t4036
#[test]
fn mailinfo_separates_subject_body_and_diffstat() -> Result {
    let p = Pair::new()?;
    p.series()?;
    let mail = p.inspect(&["format-patch", "--stdout", "-1", "HEAD~"])?;
    p.exact(&["mailinfo", "message", "patch"], &mail)?;
    p.files(&["message", "patch"])
}

// upstream=t5150
#[test]
fn mailsplit_preserves_envelopes_and_cr_choice() -> Result {
    let p = Pair::new()?;
    let mail = String::from_utf8(p.series()?)?
        .replace("Editorial notes.", "From lunch to 12:34:56 we walked.")
        .replace('\n', "\r\n");
    for root in p.roots() {
        fs::create_dir(root.join("split"))?;
    }
    for args in [
        &["mailsplit", "-osplit"][..],
        &["mailsplit", "--keep-cr", "-osplit"],
    ] {
        assert_eq!(p.exact(args, mail.as_bytes())?, b"2\n");
        p.files(&["split/0001", "split/0002"])?;
        p.run(
            args,
            b"From joe Mon Sep 17 00:00:00 2001\nDifferent message\n",
            128,
        )?;
        p.files(&["split/0001", "split/0002"])?;
        for root in p.roots() {
            for name in ["0001", "0002"] {
                fs::remove_file(root.join("split").join(name))?;
            }
        }
    }
    Ok(())
}

// upstream=t8005
#[test]
fn porcelain_ranges_follow_unicode_edits() -> Result {
    let p = Pair::new()?;
    p.write("story", "first\ncafé\nthird\n".as_bytes())?;
    p.commit("édition")?;
    p.same(&["blame", "--line-porcelain", "-L", "2,3", "--", "story"])?;
    p.same(&["blame", "--porcelain", "--", "story"])
}

// upstream=t8012
#[test]
fn reverse_blame_tracks_last_survival() -> Result {
    let p = Pair::new()?;
    p.write("story", b"preface\nfirst\nthird\n")?;
    p.commit("remove second")?;
    p.setup(&["mv", "story", "book"])?;
    p.write("book", b"preface\nfirst\nclosing\n")?;
    p.commit("replace third and rename")?;
    p.same(&[
        "blame",
        "--reverse",
        "--line-porcelain",
        "HEAD~2..HEAD",
        "--",
        "story",
    ])
}

// upstream=t8020
#[test]
fn copied_and_moved_blocks_keep_their_origin() -> Result {
    let p = Pair::init("sha256", "files")?;
    p.write(
        "source",
        b"long copied line with several distinctive words and digits 123456789\n",
    )?;
    p.commit("original")?;
    p.write("story",b"third\nfirst\nsecond\nlong copied line with several distinctive words and digits 123456789\n")?;
    p.commit("reuse")?;
    p.setup(&["repack", "-ad"])?;
    p.same(&[
        "blame",
        "-M1",
        "-C",
        "-C",
        "-C",
        "--line-porcelain",
        "HEAD",
        "--",
        "story",
    ])
}

// upstream=t7810
#[test]
fn grep_distinguishes_index_worktree_and_untracked() -> Result {
    let p = Pair::new()?;
    p.write("story", b"second staged\n")?;
    p.setup(&["add", "story"])?;
    p.write("story", b"second working\n")?;
    p.write("loose", b"second loose\n")?;
    p.write(".gitignore", b"hidden\n")?;
    p.write("hidden", b"second ignored\n")?;
    for source in ["--cached", "--untracked"] {
        p.same(&["grep", source, "-n", "second"])?;
    }
    p.same(&["grep", "second"])?;
    p.same(&["grep", "second", "HEAD"])?;
    let [a, b] = p.run(&["grep", "ignored"], &[], 1)?;
    assert!(a.stdout.is_empty() && b.stdout.is_empty());
    Ok(())
}

// upstream=t7812
#[test]
fn grep_patterns_counts_and_disjoint_context() -> Result {
    let p = Pair::new()?;
    p.write("story", b"start\nCat 12\ncatapult\n.\n.\n.\ndog 34\nend\n")?;
    p.same(&["grep", "-in", "-C1", "-E", "^(cat|dog) [0-9]+$"])?;
    p.same(&["grep", "-ivwc", "-e", "cat", "-e", "dog"])?;
    p.same(&["grep", "-Fn", "-e", ".", "-e", "34"])
}

// upstream=t7816
#[test]
fn grep_binary_notice_and_summary() -> Result {
    let p = Pair::new()?;
    p.write("data", b"\0second\nsecond\n")?;
    p.commit("binary")?;
    p.same(&["grep", "second"])?;
    p.same(&["grep", "-l", "second"])?;
    p.same(&["grep", "-c", "second"])
}

fn archive(format: &str) -> Result {
    let p = Pair::new()?;
    p.write(
        ".gitattributes",
        b"pkg/private export-ignore\npkg/version export-subst\n",
    )?;
    p.write("pkg/version", b"$Format:%H %s$\n")?;
    p.write("pkg/private", b"omitted")?;
    p.write("pkg/raw", b"\0bytes\xff")?;
    p.commit("release")?;
    p.write(".gitattributes", b"pkg/raw export-ignore\n")?;
    p.run(
        &[
            "archive",
            &format!("--format={format}"),
            "--prefix=build/",
            "-o",
            "result",
            "HEAD",
            "pkg",
        ],
        &[],
        0,
    )?;
    let [a, b] = p.roots();
    let script = r#"
import sys, tarfile, zipfile
def contents(path):
    if sys.argv[1] == 'zip':
        with zipfile.ZipFile(path) as z:
            return [(i.filename, z.read(i)) for i in z.infolist() if not i.is_dir()]
    with tarfile.open(path) as t:
        return [(i.name, t.extractfile(i).read()) for i in t if i.isfile()]
a,b = map(contents, sys.argv[2:])
assert a == b and len(a) == 2 and a[1][0] == 'build/pkg/version' and a[1][1].endswith(b' release\n'), (a,b)
"#;
    let out = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args(["-c", script, format])
        .arg(a.join("result"))
        .arg(b.join("result"))
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

// upstream=t5001
#[test]
fn tar_projects_committed_export_attributes() -> Result {
    archive("tar")
}

// upstream=t5002
#[test]
fn zip_projects_committed_export_attributes() -> Result {
    archive("zip")
}

// upstream=t7001
#[test]
fn move_previews_directories_and_forces_replacement() -> Result {
    let p = Pair::new()?;
    p.write("draft/one", b"one\n")?;
    p.write("draft/two", b"two\n")?;
    p.commit("drafts")?;
    p.write("draft/one", b"unstaged\n")?;
    p.same(&["mv", "-n", "draft", "final"])?;
    p.files(&["draft/one", "draft/two"])?;
    p.state()?;
    p.same(&["mv", "draft", "final"])?;
    p.state()?;
    p.same(&["mv", "-f", "final/one", "story"])?;
    p.files(&["story", "final/two"])?;
    p.state()
}

// upstream=t7002
#[test]
fn move_unpopulated_gitlink_preserves_object_and_mode() -> Result {
    let p = Pair::new()?;
    let id = String::from_utf8(p.inspect(&["rev-parse", "HEAD"])?)?;
    p.setup(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{},module", id.trim()),
    ])?;
    for root in p.roots() {
        fs::create_dir(root.join("module"))?;
    }
    p.same(&["mv", "-n", "module", "lib"])?;
    p.same(&["mv", "module", "lib"])?;
    for root in p.roots() {
        assert!(root.join("lib").is_dir() && !root.join("module").exists());
    }
    p.state()?;
    // A configured module with unstaged metadata must not move.
    let config = b"[submodule \"docs\"]\n\tpath = lib\n\turl = ../docs\n";
    p.write(".gitmodules", config)?;
    p.setup(&["add", ".gitmodules"])?;
    p.setup(&["commit", "-m", "configure module"])?;
    p.write(
        ".gitmodules",
        &[config.as_slice(), b"# pending edit\n"].concat(),
    )?;
    p.run(&["mv", "lib", "moved"], &[], 128)?;
    p.files(&[".gitmodules"])?;
    p.state()
}

// upstream=t6030
#[test]
fn bisect_marks_skip_terms_and_reset() -> Result {
    let p = Pair::new()?;
    for i in 1..=8 {
        p.write("story", format!("revision {i}\n").as_bytes())?;
        p.commit(&format!("step {i}"))?;
    }
    p.run(
        &["bisect", "start", "--no-checkout", "main", "main~8"],
        &[],
        0,
    )?;
    for mark in [&["good"][..], &["skip", "main~1"], &["bad"]] {
        p.inspect(&["rev-parse", "--verify", "BISECT_HEAD"])?;
        let mut args = vec!["bisect"];
        args.extend(mark);
        p.run(&args, &[], 0)?;
        p.inspect(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/bisect",
        ])?;
    }
    p.run(&["bisect", "reset"], &[], 0)?;
    p.run(
        &[
            "bisect",
            "start",
            "--term-old=fast",
            "--term-new=slow",
            "main",
            "main~8",
        ],
        &[],
        0,
    )?;
    p.same(&["bisect", "terms"])?;
    p.state()?;
    p.run(&["bisect", "fast"], &[], 0)?;
    p.state()?;
    p.run(&["bisect", "reset"], &[], 0)?;
    p.inspect(&["symbolic-ref", "HEAD"])?;
    p.state()
}

// upstream=t7300
#[test]
fn clean_previews_and_removes_with_exclusions() -> Result {
    let p = Pair::new()?;
    p.write(".gitignore", b"*.tmp\n")?;
    p.commit("ignore scratch files")?;
    p.write("scratch/item", b"untracked")?;
    p.write("save.keep", b"retained")?;
    p.write("old.tmp", b"ignored")?;
    p.same(&["clean", "-n"])?;
    p.same(&["clean", "-nd"])?;
    p.same(&["clean", "-ndX"])?;
    p.same(&["clean", "-ndx", "-e", "*.keep"])?;
    p.state()?;
    p.same(&["clean", "-fdX"])?;
    p.state()?;
    p.same(&["clean", "-fdx", "-e", "*.keep"])?;
    p.files(&["save.keep", "story"])?;
    p.state()
}

// upstream=t0008
#[test]
fn ignore_precedence_escaped_literals_and_negation() -> Result {
    let p = Pair::new()?;
    p.write(".git/info/exclude", b"*.log\ncache/\n")?;
    p.write(
        ".gitignore",
        b"!keep.log\n\\#memo\n\\!alert\n*.tmp\n!cache/public\n",
    )?;
    p.write("docs/.gitignore", b"!review.tmp\n")?;
    p.same(&[
        "check-ignore",
        "-v",
        "-n",
        "--",
        "keep.log",
        "other.log",
        "cache/public",
        "#memo",
        "!alert",
        "docs/review.tmp",
        "docs/other.tmp",
        "plain",
    ])?;
    p.exact(
        &["check-ignore", "-v", "-z", "--stdin"],
        b"keep.log\0other.log\0#memo\0",
    )?;
    Ok(())
}

// upstream=t3900
#[test]
fn stash_keep_index_restore_and_branch() -> Result {
    let p = Pair::init("sha1", "reftable")?;
    p.write("story", b"staged\n")?;
    p.setup(&["add", "story"])?;
    p.write("story", b"unstaged\n")?;
    p.write("notes", b"untracked\n")?;
    p.run(
        &[
            "stash",
            "push",
            "--include-untracked",
            "--keep-index",
            "-m",
            "review",
        ],
        &[],
        0,
    )?;
    p.state()?;
    p.same(&["stash", "list"])?;
    p.same(&["stash", "show", "-p"])?;
    p.setup(&["reset", "--hard"])?;
    p.run(&["stash", "apply", "--index"], &[], 0)?;
    p.files(&["story", "notes"])?;
    p.state()?;
    p.run(&["stash", "push", "-u", "-m", "second"], &[], 0)?;
    p.same(&["stash", "list"])?;
    p.run(&["stash", "drop", "stash@{1}"], &[], 0)?;
    p.same(&["stash", "list"])?;
    p.run(&["stash", "pop", "--index"], &[], 0)?;
    p.state()?;
    p.run(&["stash", "push", "-u", "-m", "branch"], &[], 0)?;
    p.run(&["stash", "branch", "review"], &[], 0)?;
    p.inspect(&["symbolic-ref", "HEAD"])?;
    p.files(&["story", "notes"])?;
    p.same(&["stash", "list"])?;
    p.state()
}
