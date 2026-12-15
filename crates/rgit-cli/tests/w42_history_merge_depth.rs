//! Wave 42-4 (PWR-779): End-to-end CLI, C Git differential, and ADR-0003
//! failpoint tests for:
//! - Octopus merge replay in `rebase --rebase-merges` & `--remerge-diff` (`REQ-MERGE-820`, `REQ-MERGE-821`)
//! - `history squash` & hunk-level `history split` (`REQ-MERGE-822`, `REQ-MERGE-823`)
//! - `cherry-pick` & `revert` revision ranges, `--empty`, and `--ff` (`REQ-MERGE-824`, `REQ-MERGE-825`)
//! - `checkout -m` / `switch -m` conflict depth & `commit` after `stash pop` conflicts (`REQ-MERGE-826`)
//! - `patch-id` on combined merge patches (`REQ-MERGE-827`)

use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
};

use crate::lifecycle_support::proc::{DEADLINE, Result, describe, identity, isolate, run_within};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
const HASHES: [&str; 2] = ["sha1", "sha256"];

struct Fixture {
    dir: tempfile::TempDir,
    tool: &'static str,
}

impl Fixture {
    fn new(tool: &'static str, hash: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("repo"))?;
        let f = Self { dir, tool };
        f.git(&["init", "-qb", "main", &format!("--object-format={hash}")])?;
        Ok(f)
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn cmd(&self, bin: &str) -> Command {
        let mut cmd = Command::new(bin);
        isolate(&mut cmd, self.dir.path());
        identity(&mut cmd, 1_700_000_000);
        cmd.current_dir(self.path())
            .env("GIT_EDITOR", ":")
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("LC_ALL", "C");
        cmd
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let out = run_within(self.cmd("git").args(args), DEADLINE)?;
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            describe(&out)
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_raw(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = self.cmd(self.tool);
        cmd.env("GIT_COMMITTER_DATE", "1700010000 +0000").args(args);
        run_within(&mut cmd, DEADLINE)
    }

    fn run_ok(&self, args: &[&str]) -> Result<String> {
        let out = self.run_raw(args)?;
        assert!(
            out.status.success(),
            "{} {args:?} failed: {}",
            self.tool,
            describe(&out)
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_with_failpoint(&self, args: &[&str], failpoint: &str) -> Result<Output> {
        let mut cmd = self.cmd(self.tool);
        cmd.env("GIT_COMMITTER_DATE", "1700010000 +0000")
            .env("RGIT_FAILPOINT", failpoint)
            .args(args);
        run_within(&mut cmd, DEADLINE)
    }

    fn write(&self, rel: &str, data: impl AsRef<[u8]>) -> Result {
        let full = self.path().join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, data)?;
        Ok(())
    }

    fn read(&self, rel: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.path().join(rel))?)
    }

    fn commit(&self, rel: &str, data: impl AsRef<[u8]>, msg: &str) -> Result<String> {
        self.write(rel, data)?;
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-qm", msg])?;
        self.rev("HEAD")
    }

    fn rev(&self, spec: &str) -> Result<String> {
        Ok(self
            .git(&["rev-parse", "--verify", "-q", spec])?
            .trim()
            .to_owned())
    }

    fn fsck(&self) -> Result {
        self.git(&["fsck", "--strict"])?;
        Ok(())
    }
}

fn pair(hash: &str, setup: impl Fn(&Fixture) -> Result) -> Result<(Fixture, Fixture)> {
    let expected = Fixture::new("git", hash)?;
    let actual = Fixture::new(RGIT, hash)?;
    setup(&expected)?;
    setup(&actual)?;
    Ok((expected, actual))
}

#[test]
fn octopus_rebase_merges_replays_cleanly_and_refuses_conflicts_without_corruption() -> Result {
    for hash in HASHES {
        let (expected, actual) = pair(hash, |f| {
            f.commit("base.txt", "base\n", "base")?;
            f.git(&["checkout", "-qb", "work"])?;
            f.commit("p0.txt", "p0\n", "branch p0")?;
            f.git(&["checkout", "-qb", "b1", "HEAD~1"])?;
            f.commit("p1.txt", "p1\n", "branch p1")?;
            f.git(&["checkout", "-qb", "b2", "HEAD~1"])?;
            f.commit("p2.txt", "p2\n", "branch p2")?;
            f.git(&["checkout", "-q", "work"])?;
            f.git(&["merge", "--no-ff", "-m", "octopus merge", "b1", "b2"])?;
            f.commit("after.txt", "after\n", "after octopus")?;

            // Advance main with an independent change so rebase replays the octopus graph.
            f.git(&["checkout", "-q", "main"])?;
            f.commit("upstream.txt", "upstream\n", "upstream")?;
            f.git(&["checkout", "-q", "work"])?;
            Ok(())
        })?;

        expected.run_ok(&["rebase", "--rebase-merges", "main"])?;
        actual.run_ok(&["rebase", "--rebase-merges", "main"])?;

        // Verify replayed octopus merge has 3 parents, exact message, exact tree, and passes fsck.
        let exp_parents = expected.git(&["rev-list", "--parents", "-n", "1", "HEAD~1"])?;
        let act_parents = actual.git(&["rev-list", "--parents", "-n", "1", "HEAD~1"])?;
        assert_eq!(
            exp_parents.split_whitespace().count(),
            4,
            "expected commit + 3 parents: {exp_parents}"
        );
        assert_eq!(
            act_parents.split_whitespace().count(),
            4,
            "actual commit + 3 parents: {act_parents}"
        );
        assert_eq!(
            expected.git(&["log", "-1", "--format=%s", "HEAD~1"])?,
            actual.git(&["log", "-1", "--format=%s", "HEAD~1"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD~1"])?,
            actual.git(&["ls-tree", "-r", "HEAD~1"])?
        );
        actual.fsck()?;

        // CLI `show --remerge-diff` and `log --remerge-diff` on the replayed octopus merge.
        let clean_show =
            actual.run_ok(&["show", "--remerge-diff", "--format=format:", "HEAD~1"])?;
        assert!(
            clean_show.trim().is_empty(),
            "unexpected remerge-diff: {clean_show}"
        );

        // Conflicting octopus merge during rebase --rebase-merges must refuse cleanly
        // without corrupting state, and `rebase --abort` restores original tip.
        let conflict = Fixture::new(RGIT, hash)?;
        conflict.commit("shared.txt", "base\n", "base")?;
        conflict.git(&["checkout", "-qb", "work"])?;
        conflict.commit("p0.txt", "p0\n", "branch p0")?;
        conflict.git(&["checkout", "-qb", "b1", "HEAD~1"])?;
        conflict.commit("p1.txt", "p1\n", "branch p1")?;
        conflict.git(&["checkout", "-qb", "b2", "HEAD~1"])?;
        conflict.commit("shared.txt", "from-b2\n", "branch p2 modifies shared")?;
        conflict.git(&["checkout", "-q", "work"])?;
        conflict.git(&["merge", "--no-ff", "-m", "octo clean on base", "b1", "b2"])?;
        let orig_work = conflict.rev("work")?;

        // Advance main touching shared.txt so b2's merge conflicts with main!
        conflict.git(&["checkout", "-q", "main"])?;
        conflict.commit("shared.txt", "from-main\n", "main modifies shared")?;
        conflict.git(&["checkout", "-q", "work"])?;

        let fail = conflict.run_raw(&["rebase", "--rebase-merges", "main"])?;
        assert!(
            !fail.status.success(),
            "conflicting octopus rebase must refuse"
        );
        conflict.fsck()?;
        // Abort cleanly restores work to orig_work.
        if conflict.path().join(".git/rgit-integration").exists() {
            conflict.run_ok(&["rebase", "--abort"])?;
        }
        assert_eq!(conflict.rev("HEAD")?, orig_work);
        assert_eq!(conflict.read("shared.txt")?, b"from-b2\n");
        conflict.fsck()?;
    }

    // ADR-0003 failpoint crash & abort/continue recovery during octopus rebase.
    {
        for fp in [
            "integration.before-checkout:error",
            "integration.after-ref:error",
        ] {
            let f = Fixture::new(RGIT, "sha1")?;
            f.commit("base.txt", "base\n", "base")?;
            f.git(&["checkout", "-qb", "work"])?;
            f.commit("p0.txt", "p0\n", "p0")?;
            f.git(&["checkout", "-qb", "b1", "HEAD~1"])?;
            f.commit("p1.txt", "p1\n", "p1")?;
            f.git(&["checkout", "-qb", "b2", "HEAD~1"])?;
            f.commit("p2.txt", "p2\n", "p2")?;
            f.git(&["checkout", "-q", "work"])?;
            f.git(&["merge", "--no-ff", "-m", "octo", "b1", "b2"])?;
            let orig = f.rev("work")?;
            f.git(&["checkout", "-q", "main"])?;
            f.commit("up.txt", "up\n", "upstream")?;
            f.git(&["checkout", "-q", "work"])?;

            let out = f.run_with_failpoint(&["rebase", "--rebase-merges", "main"], fp)?;
            assert!(!out.status.success(), "failpoint {fp} must fail");
            f.fsck()?;
            f.run_ok(&["rebase", "--abort"])?;
            assert_eq!(f.rev("HEAD")?, orig);
            f.run_ok(&["rebase", "--rebase-merges", "main"])?;
            assert_eq!(
                f.git(&["rev-list", "--parents", "-n", "1", "HEAD"])?
                    .split_whitespace()
                    .count(),
                4
            );
            f.fsck()?;
        }
    }

    Ok(())
}

#[test]
fn history_squash_replays_descendants_updates_sibling_branches_and_survives_failpoints() -> Result {
    for hash in HASHES {
        let f = Fixture::new(RGIT, hash)?;
        let c1 = f.commit("a.txt", "a\n", "first")?;
        let c2 = f.commit("b.txt", "b\n", "second")?;
        let c3 = f.commit("c.txt", "c\n", "third")?;
        let c4 = f.commit("d.txt", "d\n", "fourth")?;
        // Create sibling branches pointing at c1 (parent), c2 (squashed), and c3 (descendant).
        f.git(&["branch", "at-parent", &c1])?;
        f.git(&["branch", "at-target", &c2])?;
        f.git(&["branch", "at-child", &c3])?;
        let tree_before = f.git(&["rev-parse", "HEAD^{tree}"])?;

        // Dry-run previews HEAD and all sibling branches without mutating any ref.
        let dry = f.run_ok(&[
            "history",
            "squash",
            "HEAD~2",
            "--ref-action=branches",
            "-m",
            "squashed c1+c2",
            "--dry-run",
        ])?;
        assert!(dry.contains("update refs/heads/main "), "{dry}");
        assert!(dry.contains("update refs/heads/at-parent "), "{dry}");
        assert!(dry.contains("update refs/heads/at-target "), "{dry}");
        assert!(dry.contains("update refs/heads/at-child "), "{dry}");
        assert_eq!(f.rev("main")?, c4);
        assert_eq!(f.rev("at-child")?, c3);

        // With --ref-action=head, sibling branches are NOT moved.
        let head_only = Fixture::new(RGIT, hash)?;
        let h1 = head_only.commit("a.txt", "a\n", "first")?;
        let h2 = head_only.commit("b.txt", "b\n", "second")?;
        let h3 = head_only.commit("c.txt", "c\n", "third")?;
        head_only.git(&["branch", "sib", &h2])?;
        head_only.run_ok(&[
            "history",
            "squash",
            &h2,
            "--ref-action=head",
            "-m",
            "combined root",
        ])?;
        assert_eq!(head_only.rev("sib")?, h2, "--ref-action=head keeps sibling");
        assert_ne!(head_only.rev("main")?, h3);
        assert_eq!(
            head_only
                .git(&["log", "--format=%s"])?
                .lines()
                .collect::<Vec<_>>(),
            vec!["third", "combined root"]
        );
        // Squashing into root commit produces a new root commit (0 parents).
        assert_eq!(
            head_only
                .git(&["rev-list", "--parents", "-n", "1", "HEAD~1"])?
                .split_whitespace()
                .count(),
            1
        );
        // Squashing a root commit is refused cleanly before any write.
        let root_err = head_only.run_raw(&["history", "squash", "HEAD~1", "-m", "nope"])?;
        assert!(!root_err.status.success());
        assert_eq!(head_only.rev("sib")?, h2);
        let _ = h1;
        head_only.fsck()?;

        // Real run with --ref-action=branches moves main AND all 3 sibling branches.
        f.run_ok(&[
            "history",
            "squash",
            "HEAD~2",
            "--ref-action=branches",
            "-m",
            "squashed c1+c2",
        ])?;
        assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"])?, tree_before);
        let subjects: Vec<_> = f
            .git(&["log", "--format=%s"])?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(subjects, vec!["fourth", "third", "squashed c1+c2"]);
        let new_root = f.rev("HEAD~2")?;
        let new_c3 = f.rev("HEAD~1")?;
        assert_eq!(f.rev("at-parent")?, new_root);
        assert_eq!(f.rev("at-target")?, new_root);
        assert_eq!(f.rev("at-child")?, new_c3);
        assert_eq!(
            f.git(&["rev-parse", "at-child^{tree}"])?,
            f.git(&["rev-parse", "HEAD~1^{tree}"])?
        );
        f.fsck()?;
    }

    // ADR-0003 failpoint tests for history squash.
    {
        let f = Fixture::new(RGIT, "sha1")?;
        let _c1 = f.commit("a.txt", "a\n", "one")?;
        let c2 = f.commit("b.txt", "b\n", "two")?;
        let c3 = f.commit("c.txt", "c\n", "three")?;
        f.git(&["branch", "sib", &c2])?;

        // Fail before HEAD ref update: neither main nor sib moves, retry succeeds.
        let out = f.run_with_failpoint(
            &[
                "history",
                "squash",
                "HEAD~1",
                "--ref-action=branches",
                "-m",
                "one+two",
            ],
            "integration.history-before-ref:error",
        )?;
        assert!(!out.status.success());
        assert_eq!(f.rev("main")?, c3);
        assert_eq!(f.rev("sib")?, c2);
        f.fsck()?;

        // Retry succeeds cleanly.
        f.run_ok(&[
            "history",
            "squash",
            "HEAD~1",
            "--ref-action=branches",
            "-m",
            "one+two",
        ])?;
        assert_eq!(f.rev("sib")?, f.rev("HEAD~1")?);
        f.fsck()?;

        // Fail before sibling ref update: main moved cleanly (fsck-clean), sib untouched.
        let f2 = Fixture::new(RGIT, "sha1")?;
        let _x1 = f2.commit("a.txt", "a\n", "one")?;
        let x2 = f2.commit("b.txt", "b\n", "two")?;
        let x3 = f2.commit("c.txt", "c\n", "three")?;
        f2.git(&["branch", "sib", &x2])?;
        let out2 = f2.run_with_failpoint(
            &[
                "history",
                "squash",
                "HEAD~1",
                "--ref-action=branches",
                "-m",
                "one+two",
            ],
            "integration.history-before-sibling-refs:error",
        )?;
        assert!(!out2.status.success());
        assert_ne!(f2.rev("main")?, x3);
        assert_eq!(f2.rev("sib")?, x2);
        f2.fsck()?;
    }

    Ok(())
}

#[test]
fn history_split_supports_pathspecs_hunk_specs_and_failpoint_durability() -> Result {
    for hash in HASHES {
        // 1) Hunk-level split of a single file with 3 separated hunks + descendant replay.
        let f = Fixture::new(RGIT, hash)?;
        let base_text: String = (1..=30).map(|i| format!("line-{i}\n")).collect();
        f.commit("doc.txt", &base_text, "base")?;

        let mut modified = String::new();
        for i in 1..=30 {
            match i {
                2 => modified.push_str("line-2-hunk1\n"),
                15 => modified.push_str("line-15-hunk2\n"),
                29 => modified.push_str("line-29-hunk3\n"),
                _ => modified.push_str(&format!("line-{i}\n")),
            }
        }
        let target = f.commit("doc.txt", &modified, "three hunks")?;
        let _desc = f.commit("other.txt", "descendant\n", "descendant")?;
        f.git(&["branch", "at-target", &target])?;
        let final_tree = f.git(&["rev-parse", "HEAD^{tree}"])?;

        // Split hunks 1 and 3 into the first commit, leaving hunk 2 in the second commit!
        f.run_ok(&[
            "history",
            "split",
            "HEAD~1",
            "--hunks",
            "1,3",
            "--ref-action=branches",
            "-m",
            "hunks 1 and 3",
            "-m",
            "hunk 2",
        ])?;
        assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"])?, final_tree);
        let subjects: Vec<_> = f
            .git(&["log", "--format=%s"])?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            subjects,
            vec!["descendant", "hunk 2", "hunks 1 and 3", "base"]
        );

        let first_doc = f.git(&["show", "HEAD~2:doc.txt"])?;
        assert!(first_doc.contains("line-2-hunk1\n"), "{first_doc}");
        assert!(
            first_doc.contains("line-15\n"),
            "hunk 2 must NOT be in first commit: {first_doc}"
        );
        assert!(!first_doc.contains("line-15-hunk2\n"), "{first_doc}");
        assert!(first_doc.contains("line-29-hunk3\n"), "{first_doc}");

        let second_doc = f.git(&["show", "HEAD~1:doc.txt"])?;
        assert_eq!(second_doc, modified);
        assert_eq!(f.rev("at-target")?, f.rev("HEAD~1")?);
        f.fsck()?;

        // 2) Path-qualified hunk spec + multi-pathspec non-interactive split.
        let f2 = Fixture::new(RGIT, hash)?;
        let a_base: String = (1..=20).map(|i| format!("a-{i}\n")).collect();
        f2.write("a.txt", &a_base)?;
        f2.write("b.txt", "b-0\n")?;
        f2.git(&["add", "."])?;
        f2.git(&["commit", "-qm", "init"])?;

        let a_mod: String = (1..=20)
            .map(|i| match i {
                2 => "a-2-changed\n".to_owned(),
                19 => "a-19-changed\n".to_owned(),
                _ => format!("a-{i}\n"),
            })
            .collect();
        f2.write("a.txt", &a_mod)?;
        f2.write("b.txt", "b-1\n")?;
        f2.git(&["add", "."])?;
        f2.git(&["commit", "-qm", "combo"])?;

        f2.run_ok(&[
            "history",
            "split",
            "HEAD",
            "--hunks",
            "a.txt:1",
            "-m",
            "only a hunk 1",
            "-m",
            "rest",
        ])?;
        let a_first = f2.git(&["show", "HEAD~1:a.txt"])?;
        assert!(a_first.contains("a-2-changed\n"));
        assert!(a_first.contains("a-19\n"));
        assert_eq!(f2.git(&["show", "HEAD~1:b.txt"])?, "b-0\n");
        assert_eq!(f2.git(&["show", "HEAD:a.txt"])?, a_mod);
        assert_eq!(f2.git(&["show", "HEAD:b.txt"])?, "b-1\n");

        // Out-of-range hunk index and selecting all hunks (empty second commit) are refused.
        let tip = f2.rev("HEAD")?;
        let bad_oob = f2.run_raw(&["history", "split", "HEAD", "--hunks", "99", "-m", "x"])?;
        assert!(!bad_oob.status.success());
        assert_eq!(f2.rev("HEAD")?, tip);

        let bad_all = f2.run_raw(&["history", "split", "HEAD", "--hunks", "1,2", "-m", "x"])?;
        assert!(!bad_all.status.success());
        assert_eq!(f2.rev("HEAD")?, tip);
        f2.fsck()?;
    }

    // ADR-0003 failpoint recovery for hunk-level history split.
    {
        let f = Fixture::new(RGIT, "sha1")?;
        let base_text: String = (1..=20).map(|i| format!("line-{i}\n")).collect();
        f.commit("doc.txt", &base_text, "base")?;
        let mod_text: String = (1..=20)
            .map(|i| match i {
                2 => "h1\n".to_owned(),
                19 => "h2\n".to_owned(),
                _ => format!("line-{i}\n"),
            })
            .collect();
        let before = f.commit("doc.txt", &mod_text, "both")?;
        let out = f.run_with_failpoint(
            &[
                "history", "split", "HEAD", "--hunks", "1", "-m", "p1", "-m", "p2",
            ],
            "integration.history-before-ref:error",
        )?;
        assert!(!out.status.success());
        assert_eq!(f.rev("HEAD")?, before);
        f.fsck()?;

        f.run_ok(&[
            "history", "split", "HEAD", "--hunks", "1", "-m", "p1", "-m", "p2",
        ])?;
        assert_eq!(
            f.git(&["log", "--format=%s"])?.lines().collect::<Vec<_>>(),
            vec!["p2", "p1", "base"]
        );
        f.fsck()?;
    }

    Ok(())
}

#[test]
fn cherry_pick_and_revert_ranges_match_c_git_order_and_semantics() -> Result {
    for hash in HASHES {
        let (expected, actual) = pair(hash, |f| {
            f.commit("f0.txt", "0\n", "c0")?;
            f.git(&["checkout", "-qb", "feat"])?;
            f.commit("f1.txt", "1\n", "c1")?;
            f.commit("f2.txt", "2\n", "c2")?;
            f.commit("f3.txt", "3\n", "c3")?;
            f.git(&["checkout", "-q", "main"])?;
            f.commit("other.txt", "other\n", "other")?;
            Ok(())
        })?;

        // 1) cherry-pick A..B (oldest-first topological order)
        expected.git(&["checkout", "-qb", "cp-dots", "main"])?;
        actual.git(&["checkout", "-qb", "cp-dots", "main"])?;
        expected.run_ok(&["cherry-pick", "feat~3..feat"])?;
        actual.run_ok(&["cherry-pick", "feat~3..feat"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );

        // 2) cherry-pick ^A B
        expected.git(&["checkout", "-qb", "cp-caret", "main"])?;
        actual.git(&["checkout", "-qb", "cp-caret", "main"])?;
        expected.run_ok(&["cherry-pick", "^feat~2", "feat"])?;
        actual.run_ok(&["cherry-pick", "^feat~2", "feat"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );

        // 3) revert A..B (newest-first topological order!)
        expected.git(&["checkout", "-qb", "rev-dots", "feat"])?;
        actual.git(&["checkout", "-qb", "rev-dots", "feat"])?;
        expected.run_ok(&["revert", "--no-edit", "feat~3..feat"])?;
        actual.run_ok(&["revert", "--no-edit", "feat~3..feat"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );

        // 4) revert ^A B (newest-first!)
        expected.git(&["checkout", "-qb", "rev-caret", "feat"])?;
        actual.git(&["checkout", "-qb", "rev-caret", "feat"])?;
        expected.run_ok(&["revert", "--no-edit", "^feat~2", "feat"])?;
        actual.run_ok(&["revert", "--no-edit", "^feat~2", "feat"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );

        // 5) Empty commit range refuses with exit 128 without writing.
        let before = actual.rev("HEAD")?;
        let exp_empty = expected.run_raw(&["cherry-pick", "feat..feat"])?;
        let act_empty = actual.run_raw(&["cherry-pick", "feat..feat"])?;
        assert_eq!(exp_empty.status.code(), Some(128));
        assert_eq!(act_empty.status.code(), Some(128));
        assert_eq!(actual.rev("HEAD")?, before);

        actual.fsck()?;
    }
    Ok(())
}

#[test]
fn cherry_pick_range_empty_modes_and_ff_match_c_git_with_failpoints() -> Result {
    for hash in HASHES {
        let (expected, actual) = pair(hash, |f| {
            f.commit("base.txt", "0\n", "base")?;
            f.git(&["checkout", "-qb", "topic"])?;
            f.commit("a.txt", "a\n", "add a")?;
            f.commit("dup.txt", "same\n", "add dup")?;
            f.commit("b.txt", "b\n", "add b")?;

            // main already has dup.txt with identical content -> "add dup" becomes empty!
            f.git(&["checkout", "-q", "main"])?;
            f.commit("dup.txt", "same\n", "main dup")?;
            Ok(())
        })?;

        // --empty=drop over range topic~3..topic
        expected.git(&["checkout", "-qb", "drop-b", "main"])?;
        actual.git(&["checkout", "-qb", "drop-b", "main"])?;
        expected.run_ok(&["cherry-pick", "--empty=drop", "topic~3..topic"])?;
        actual.run_ok(&["cherry-pick", "--empty=drop", "topic~3..topic"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );
        assert_eq!(
            expected.git(&["ls-tree", "-r", "HEAD"])?,
            actual.git(&["ls-tree", "-r", "HEAD"])?
        );

        // --empty=keep over range topic~3..topic
        expected.git(&["checkout", "-qb", "keep-b", "main"])?;
        actual.git(&["checkout", "-qb", "keep-b", "main"])?;
        expected.run_ok(&["cherry-pick", "--empty=keep", "topic~3..topic"])?;
        actual.run_ok(&["cherry-pick", "--empty=keep", "topic~3..topic"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );

        // --empty=stop over range topic~3..topic stops at "add dup", --skip finishes "add b".
        expected.git(&["checkout", "-qb", "stop-b", "main"])?;
        actual.git(&["checkout", "-qb", "stop-b", "main"])?;
        let e_stop = expected.run_raw(&["cherry-pick", "--empty=stop", "topic~3..topic"])?;
        let a_stop = actual.run_raw(&["cherry-pick", "--empty=stop", "topic~3..topic"])?;
        assert_eq!(e_stop.status.code(), Some(1));
        assert_eq!(a_stop.status.code(), Some(1));
        expected.run_ok(&["cherry-pick", "--skip"])?;
        actual.run_ok(&["cherry-pick", "--skip"])?;
        assert_eq!(
            expected.git(&["log", "--format=%s"])?,
            actual.git(&["log", "--format=%s"])?
        );

        // cherry-pick --ff on range topic~3..topic from base (parent matches HEAD) fast-forwards directly to topic!
        expected.git(&["checkout", "-qb", "ff-b", "topic~3"])?;
        actual.git(&["checkout", "-qb", "ff-b", "topic~3"])?;
        expected.run_ok(&["cherry-pick", "--ff", "topic~3..topic"])?;
        actual.run_ok(&["cherry-pick", "--ff", "topic~3..topic"])?;
        assert_eq!(expected.rev("HEAD")?, expected.rev("topic")?);
        assert_eq!(actual.rev("HEAD")?, actual.rev("topic")?);

        // cherry-pick --ff refuses dirty index before any write.
        actual.git(&["checkout", "-qb", "ff-dirty", "topic~3"])?;
        let dirty_before = actual.rev("HEAD")?;
        actual.write("base.txt", "dirty\n")?;
        actual.git(&["add", "base.txt"])?;
        let dirty_fail = actual.run_raw(&["cherry-pick", "--ff", "topic~2"])?;
        assert!(!dirty_fail.status.success());
        assert_eq!(actual.rev("HEAD")?, dirty_before);
        actual.git(&["reset", "--hard"])?;

        actual.fsck()?;
    }

    // ADR-0003 failpoint crash & abort/retry recovery during range cherry-pick --ff.
    {
        let f = Fixture::new(RGIT, "sha1")?;
        let base = f.commit("base.txt", "0\n", "base")?;
        f.git(&["checkout", "-qb", "topic"])?;
        f.commit("a.txt", "a\n", "c1")?;
        let tip = f.commit("b.txt", "b\n", "c2")?;
        f.git(&["checkout", "-q", "main"])?;

        let out = f.run_with_failpoint(
            &["cherry-pick", "--ff", "main..topic"],
            "integration.after-ref:error",
        )?;
        assert!(!out.status.success());
        f.fsck()?;
        f.run_ok(&["cherry-pick", "--abort"])?;
        assert_eq!(f.rev("HEAD")?, base);
        f.run_ok(&["cherry-pick", "--ff", "main..topic"])?;
        assert_eq!(f.rev("HEAD")?, tip);
        f.fsck()?;
    }

    Ok(())
}

#[test]
fn checkout_merge_conflict_depth_and_post_stash_pop_conflict_commit() -> Result {
    for hash in HASHES {
        // 1) checkout -m with staged modification (clean 3-way merge)
        let (expected, actual) = pair(hash, |f| {
            f.commit("f.txt", "1\n2\n3\n4\n5\n", "base")?;
            f.git(&["checkout", "-qb", "other"])?;
            f.commit("f.txt", "1-other\n2\n3\n4\n5\n", "other")?;
            f.git(&["checkout", "-q", "main"])?;
            f.write("f.txt", "1\n2\n3\n4\n5-staged\n")?;
            f.git(&["add", "f.txt"])?;
            Ok(())
        })?;
        expected.run_ok(&["checkout", "-m", "other"])?;
        actual.run_ok(&["checkout", "-m", "other"])?;
        assert_eq!(expected.read("f.txt")?, actual.read("f.txt")?);
        assert_eq!(
            expected.git(&["ls-files", "-s"])?,
            actual.git(&["ls-files", "-s"])?
        );
        assert_eq!(expected.rev("HEAD")?, actual.rev("HEAD")?);
        actual.fsck()?;

        // 2) switch -m with staged conflicting modification -> stages 1/2/3 + conflict markers
        let (expected, actual) = pair(hash, |f| {
            f.commit("f.txt", "base\n", "base")?;
            f.git(&["checkout", "-qb", "other"])?;
            f.commit("f.txt", "other\n", "other")?;
            f.git(&["checkout", "-q", "main"])?;
            f.write("f.txt", "staged-local\n")?;
            f.git(&["add", "f.txt"])?;
            Ok(())
        })?;
        expected.run_ok(&["switch", "-m", "other"])?;
        actual.run_ok(&["switch", "-m", "other"])?;
        assert_eq!(
            expected.git(&["ls-files", "-u"])?,
            actual.git(&["ls-files", "-u"])?
        );
        assert_eq!(expected.read("f.txt")?, actual.read("f.txt")?);
        actual.fsck()?;

        // 3) checkout -m delete/modify: target deletes, local (staged & unstaged) modifies -> stages 1 & 3, file preserved!
        for staged in [false, true] {
            let (expected, actual) = pair(hash, |f| {
                f.commit("f.txt", "base\n", "base")?;
                f.git(&["checkout", "-qb", "other"])?;
                f.git(&["rm", "-q", "f.txt"])?;
                f.git(&["commit", "-qm", "delete f"])?;
                f.git(&["checkout", "-q", "main"])?;
                f.write("f.txt", "local-mod\n")?;
                if staged {
                    f.git(&["add", "f.txt"])?;
                }
                Ok(())
            })?;
            expected.run_ok(&["checkout", "-m", "other"])?;
            actual.run_ok(&["checkout", "-m", "other"])?;
            assert_eq!(
                expected.git(&["ls-files", "-u"])?,
                actual.git(&["ls-files", "-u"])?
            );
            assert_eq!(expected.read("f.txt")?, actual.read("f.txt")?);
            assert_eq!(actual.read("f.txt")?, b"local-mod\n");
            actual.fsck()?;
        }

        // 4) switch -m delete/modify: target modifies, local staged delete (`git rm`) -> stages 1 & 2, worktree gets target!
        let (expected, actual) = pair(hash, |f| {
            f.commit("f.txt", "base\n", "base")?;
            f.git(&["checkout", "-qb", "other"])?;
            f.commit("f.txt", "other-mod\n", "other mod")?;
            f.git(&["checkout", "-q", "main"])?;
            f.git(&["rm", "-q", "f.txt"])?;
            Ok(())
        })?;
        expected.run_ok(&["switch", "-m", "other"])?;
        actual.run_ok(&["switch", "-m", "other"])?;
        assert_eq!(
            expected.git(&["ls-files", "-u"])?,
            actual.git(&["ls-files", "-u"])?
        );
        assert_eq!(expected.read("f.txt")?, actual.read("f.txt")?);
        actual.fsck()?;

        // 5) checkout -m binary conflict -> stages 1/2/3 recorded without corrupting binary content!
        let (expected, actual) = pair(hash, |f| {
            f.commit("bin.dat", b"\x00base\x01\x02\x00", "base bin")?;
            f.git(&["checkout", "-qb", "other"])?;
            f.commit("bin.dat", b"\x00other\x03\x04\x00", "other bin")?;
            f.git(&["checkout", "-q", "main"])?;
            f.write("bin.dat", b"\x00local\x05\x06\x00")?;
            Ok(())
        })?;
        expected.run_ok(&["checkout", "-m", "other"])?;
        actual.run_ok(&["checkout", "-m", "other"])?;
        assert_eq!(
            expected.git(&["ls-files", "-u"])?,
            actual.git(&["ls-files", "-u"])?
        );
        assert_eq!(expected.read("bin.dat")?, actual.read("bin.dat")?);
        assert_eq!(actual.read("bin.dat")?, b"\x00other\x03\x04\x00");
        actual.fsck()?;

        // 6) stash pop & stash apply conflict -> unmerged commit refused -> resolve + `rgit add` -> `rgit commit` succeeds cleanly!
        for subcmd in ["pop", "apply"] {
            let (expected, actual) = pair(hash, |f| {
                f.commit("a.txt", "base\n", "base")?;
                f.write("a.txt", "stashed\n")?;
                f.git(&["stash", "push", "-qm", "work"])?;
                f.commit("a.txt", "upstream\n", "upstream change")?;
                Ok(())
            })?;
            let exp_out = expected.run_raw(&["stash", subcmd])?;
            let act_out = actual.run_raw(&["stash", subcmd])?;
            assert_eq!(exp_out.status.code(), Some(1), "git stash {subcmd}");
            assert_eq!(act_out.status.code(), Some(1), "rgit stash {subcmd}");
            assert_eq!(
                expected.git(&["ls-files", "-u"])?,
                actual.git(&["ls-files", "-u"])?
            );
            assert_eq!(expected.read("a.txt")?, actual.read("a.txt")?);
            // Stash entry MUST be kept on conflict even for `stash pop`.
            assert_eq!(expected.git(&["stash", "list"])?.lines().count(), 1);
            assert_eq!(actual.git(&["stash", "list"])?.lines().count(), 1);

            // Committing while still unmerged MUST be refused.
            let unmerged_commit = actual.run_raw(&["commit", "-m", "too early"])?;
            assert!(!unmerged_commit.status.success());

            // Resolve conflict, stage via `rgit add`, and commit via `rgit commit`!
            expected.write("a.txt", "resolved cleanly\n")?;
            actual.write("a.txt", "resolved cleanly\n")?;
            expected.run_ok(&["add", "a.txt"])?;
            actual.run_ok(&["add", "a.txt"])?;
            expected.run_ok(&["commit", "-m", "resolved stash conflict"])?;
            actual.run_ok(&["commit", "-m", "resolved stash conflict"])?;

            assert_eq!(expected.git(&["ls-files", "-u"])?, "");
            assert_eq!(actual.git(&["ls-files", "-u"])?, "");
            assert_eq!(
                expected.git(&["ls-tree", "-r", "HEAD"])?,
                actual.git(&["ls-tree", "-r", "HEAD"])?
            );
            assert_eq!(
                expected.git(&["log", "--format=%s"])?,
                actual.git(&["log", "--format=%s"])?
            );
            actual.fsck()?;
        }
    }

    // ADR-0003 checkout journal recovery on delete/modify conflict in `checkout -m`.
    {
        let f = Fixture::new(RGIT, "sha1")?;
        f.commit("f.txt", "base\n", "base")?;
        f.git(&["checkout", "-qb", "other"])?;
        f.git(&["rm", "-q", "f.txt"])?;
        f.git(&["commit", "-qm", "del"])?;
        f.git(&["checkout", "-q", "main"])?;
        f.write("f.txt", "local-keep\n")?;

        let crashed =
            f.run_with_failpoint(&["checkout", "-m", "other"], "switch.after-worktree:error")?;
        assert!(!crashed.status.success());
        // Recovery on next checkout completes journaled transition and preserves f.txt + stages 1 & 3!
        f.run_ok(&["checkout", "-m", "other"])?;
        assert_eq!(f.read("f.txt")?, b"local-keep\n");
        let unmerged = f.git(&["ls-files", "-u"])?;
        assert!(unmerged.contains(" 1\tf.txt"), "{unmerged}");
        assert!(unmerged.contains(" 3\tf.txt"), "{unmerged}");
        assert!(!unmerged.contains(" 2\tf.txt"), "{unmerged}");
        f.fsck()?;
    }

    Ok(())
}

#[test]
fn patch_id_cli_accepts_combined_merge_patches() -> Result {
    let f = Fixture::new(RGIT, "sha1")?;
    f.commit("a.txt", "1\n2\n3\n", "base")?;
    f.git(&["checkout", "-qb", "s"])?;
    f.commit("a.txt", "1-s\n2\n3\n", "side")?;
    f.git(&["checkout", "-q", "main"])?;
    f.commit("a.txt", "1-m\n2\n3\n", "main")?;
    let _ = f.cmd("git").args(["merge", "s"]).output()?;
    f.write("a.txt", "1-both\n2\n3\n")?;
    f.git(&["add", "a.txt"])?;
    f.git(&["commit", "-qm", "merge"])?;
    let merge_id = f.rev("HEAD")?;

    let patch = f.git(&["show", "--cc", "HEAD"])?;
    for flag in ["--stable", "--unstable", "--verbatim"] {
        let mut child = f
            .cmd(RGIT)
            .args(["patch-id", flag])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("missing stdin")?
            .write_all(patch.as_bytes())?;
        let out = crate::lifecycle_support::proc::finish(child, DEADLINE)?;
        assert!(out.status.success(), "patch-id {flag}: {}", describe(&out));
        let text = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<_> = text.split_whitespace().collect();
        assert_eq!(parts.len(), 2, "unexpected patch-id output: {text}");
        assert_eq!(parts[0].len(), 40);
        assert_eq!(parts[1], merge_id);
    }
    Ok(())
}
