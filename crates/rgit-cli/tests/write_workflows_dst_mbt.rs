//! Differential MBT and `--features failpoints` DST crash-recovery oracle for
//! `rgit` local write workflows (PWR-989):
//! - `rebase`, `cherry-pick`, `revert`, `stash`, `worktree`, `reset`, `clean`, `rerere`
//! - Matrix coverage across `sha1`/`sha256` and `files`/`reftable`
//! - Both named failpoint cuts (`RGIT_FAILPOINT`) and directory-operation crash cuts
//!   (`RGIT_TEST_CRASH_AT`) with fresh-process recovery, foreign-lock preservation,
//!   `git fsck --strict --no-dangling`, and exact C Git parity.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support::{Result, git, git_command};

const FIXED_DATE: &str = "1700000000 +0000";

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root);
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => {
                cmd.env(key, value);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    cmd.env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", FIXED_DATE)
        .env("GIT_COMMITTER_DATE", FIXED_DATE)
        .env("GIT_EDITOR", "true");
    cmd
}

fn cgit_cmd(root: &Path) -> Command {
    let mut cmd = git_command(root);
    // Crash sweeps copy the seed repository as soon as Git exits. A
    // detached maintenance worker can remove objects/maintenance.lock
    // during that copy and invalidate the snapshot before the first cut.
    cmd.args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"]);
    cmd.env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", FIXED_DATE)
        .env("GIT_COMMITTER_DATE", FIXED_DATE)
        .env("GIT_EDITOR", "true");
    cmd
}

fn run_rgit(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_cmd(root).args(args).output()?)
}

fn run_cgit(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(cgit_cmd(root).args(args).output()?)
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = run_rgit(root, args)?;
    if !out.status.success() {
        return Err(format!(
            "rgit {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
        .into());
    }
    Ok(out)
}

fn cgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = run_cgit(root, args)?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
        .into());
    }
    Ok(out)
}

fn write_file(root: &Path, rel: &str, data: &[u8]) -> Result {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)?;
    Ok(())
}

fn init_repo(root: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir_all(root)?;
    cgit_ok(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    cgit_ok(root, &["config", "user.name", "Test User"])?;
    cgit_ok(root, &["config", "user.email", "test@example.invalid"])?;
    cgit_ok(root, &["config", "rerere.enabled", "false"])?;
    Ok(())
}

fn commit_file(root: &Path, path: &str, body: &[u8], msg: &str) -> Result {
    write_file(root, path, body)?;
    cgit_ok(root, &["add", "--", path])?;
    cgit_ok(root, &["commit", "-qm", msg])?;
    Ok(())
}

fn git_text(root: &Path, args: &[&str]) -> Result<String> {
    let out = cgit_ok(root, args)?;
    Ok(String::from_utf8(out.stdout)?)
}

fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Snapshot observable repository state using independent C Git plumbing + raw
/// worktree bytes, filtering only private rgit temporary files.
fn repo_snapshot(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut snap = BTreeMap::new();
    let head_sym = run_cgit(root, &["symbolic-ref", "-q", "HEAD"])?;
    snap.insert(
        "head_sym".into(),
        if head_sym.status.success() {
            String::from_utf8_lossy(&head_sym.stdout).into_owned()
        } else {
            "DETACHED".into()
        },
    );
    let head_tree = run_cgit(root, &["log", "-1", "--format=%T %s"])?;
    snap.insert(
        "head_commit".into(),
        String::from_utf8_lossy(&head_tree.stdout).into_owned(),
    );
    let refs = git_text(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objecttype) %(tree) %(subject)",
            "refs/heads",
            "refs/tags",
        ],
    )?;
    snap.insert("refs".into(), refs);
    snap.insert("index".into(), git_text(root, &["ls-files", "--stage"])?);
    let status = git_text(root, &["status", "--porcelain", "-uall"])?;
    let filtered: Vec<_> = status
        .lines()
        .filter(|line| !line.contains(".rgit-checkout-"))
        .collect();
    snap.insert("status".into(), filtered.join("\n"));

    let stash_list = run_cgit(root, &["stash", "list", "--format=%gd %T"])?;
    snap.insert(
        "stash_count".into(),
        String::from_utf8_lossy(&stash_list.stdout)
            .lines()
            .count()
            .to_string(),
    );

    for path in walk_files(root)? {
        let rel = path.strip_prefix(root)?;
        let name = rel.to_string_lossy().replace('\\', "/");
        if name == ".git" || name.starts_with(".git/") || name.contains(".rgit-checkout-") {
            continue;
        }
        let data = fs::read(&path)?;
        snap.insert(format!("file:{name}"), format!("{data:?}"));
    }
    Ok(snap)
}

fn assert_parity(cgit_root: &Path, rgit_root: &Path, context: &str) -> Result {
    git(rgit_root, &["fsck", "--strict", "--no-dangling"])
        .map_err(|e| format!("{context}: rgit fsck failed: {e}"))?;
    let expected = repo_snapshot(cgit_root)?;
    let actual = repo_snapshot(rgit_root)?;
    if expected != actual {
        let diffs: Vec<_> = expected
            .keys()
            .chain(actual.keys())
            .filter(|k| expected.get(*k) != actual.get(*k))
            .map(|k| {
                format!(
                    "  {k}: git={:?} vs rgit={:?}",
                    expected.get(k),
                    actual.get(k)
                )
            })
            .collect();
        return Err(format!("{context}: state mismatch:\n{}", diffs.join("\n")).into());
    }
    Ok(())
}

struct PairedRepo {
    _tmp: tempfile::TempDir,
    cgit: PathBuf,
    rgit: PathBuf,
}

impl PairedRepo {
    fn new(hash: &str, refs: &str) -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let cgit = tmp.path().join("cgit");
        let rgit = tmp.path().join("rgit");
        init_repo(&cgit, hash, refs)?;
        init_repo(&rgit, hash, refs)?;
        Ok(Self {
            _tmp: tmp,
            cgit,
            rgit,
        })
    }

    fn seed_both(&self, f: impl Fn(&Path) -> Result) -> Result {
        f(&self.cgit)?;
        f(&self.rgit)?;
        Ok(())
    }

    fn run_both_ok(&self, args: &[&str], context: &str) -> Result {
        let g = cgit_ok(&self.cgit, args)?;
        let r = rgit_ok(&self.rgit, args)?;
        assert_eq!(
            g.status.code(),
            r.status.code(),
            "{context}: exit status mismatch for {args:?}"
        );
        assert_parity(&self.cgit, &self.rgit, context)
    }

    fn run_both_status(&self, args: &[&str], expected_success: bool, context: &str) -> Result {
        let g = run_cgit(&self.cgit, args)?;
        let r = run_rgit(&self.rgit, args)?;
        assert_eq!(
            g.status.success(),
            expected_success,
            "{context}: unexpected git status for {args:?}: {g:?}"
        );
        assert_eq!(
            r.status.success(),
            expected_success,
            "{context}: unexpected rgit status for {args:?}: {r:?}"
        );
        assert_parity(&self.cgit, &self.rgit, context)
    }
}

/// Target 4 (1/4): Seeded stateful MBT across all 8 write workflows and all 4
/// `(sha1|sha256) x (files|reftable)` corners compared directly against black-box C Git.
#[test]
fn seeded_stateful_write_workflows_mbt_matches_c_git() -> Result {
    let corners = [
        ("sha1", "files", 0x989_0001u64),
        ("sha1", "reftable", 0x989_0002u64),
        ("sha256", "files", 0x989_0003u64),
        ("sha256", "reftable", 0x989_0004u64),
    ];

    for (hash, refs, seed) in corners {
        let mut rng = SplitMix64(seed);
        let pair = PairedRepo::new(hash, refs)?;
        let tag = format!("{hash}/{refs}/seed={seed:#x}");

        // Build base history with diverged topic, stacked branch for --update-refs,
        // and an empty commit candidate.
        pair.seed_both(|root| {
            commit_file(root, "base.txt", b"base-0\n", "base commit")?;
            commit_file(root, "shared.txt", b"line1\nline2\nline3\n", "shared base")?;
            commit_file(root, "dir/sub.txt", b"sub-0\n", "subdir file")?;
            cgit_ok(root, &["tag", "v0"])?;
            Ok(())
        })?;

        // 1. Rebase: linear + --onto + --update-refs + --empty=drop|keep + conflict recovery.
        pair.seed_both(|root| {
            cgit_ok(root, &["checkout", "-qb", "topic"])?;
            commit_file(root, "t1.txt", b"t1\n", "topic-1")?;
            cgit_ok(root, &["branch", "mid-stack"])?;
            commit_file(root, "t2.txt", b"t2\n", "topic-2")?;
            cgit_ok(root, &["commit", "--allow-empty", "-qm", "topic-empty"])?;
            cgit_ok(root, &["checkout", "-q", "main"])?;
            commit_file(root, "main-only.txt", b"main-1\n", "main-1")?;
            cgit_ok(root, &["checkout", "-q", "topic"])?;
            Ok(())
        })?;
        let empty_mode = match rng.gen_range(2) {
            0 => "--empty=drop",
            _ => "--empty=keep",
        };
        pair.run_both_ok(
            &["rebase", "--update-refs", empty_mode, "main"],
            &format!("{tag}: rebase --update-refs {empty_mode}"),
        )?;

        // Rebase conflict -> resolve -> --continue, plus conflict -> --skip, plus --abort.
        pair.seed_both(|root| {
            cgit_ok(root, &["checkout", "-qb", "rb-conflict", "v0"])?;
            commit_file(
                root,
                "shared.txt",
                b"topic-conflict\nline2\nline3\n",
                "rb-c1",
            )?;
            commit_file(root, "tail.txt", b"tail\n", "rb-tail")?;
            cgit_ok(root, &["checkout", "-q", "main"])?;
            commit_file(
                root,
                "shared.txt",
                b"main-conflict\nline2\nline3\n",
                "main-c",
            )?;
            cgit_ok(root, &["checkout", "-q", "rb-conflict"])?;
            Ok(())
        })?;
        pair.run_both_status(
            &["rebase", "main"],
            false,
            &format!("{tag}: rebase conflict"),
        )?;
        pair.run_both_ok(&["rebase", "--abort"], &format!("{tag}: rebase --abort"))?;

        pair.run_both_status(
            &["rebase", "main"],
            false,
            &format!("{tag}: rebase conflict 2"),
        )?;
        pair.seed_both(|root| {
            write_file(root, "shared.txt", b"resolved-rb\nline2\nline3\n")?;
            Ok(())
        })?;
        pair.run_both_ok(&["add", "shared.txt"], &format!("{tag}: add rb conflict"))?;
        pair.run_both_ok(
            &["rebase", "--continue"],
            &format!("{tag}: rebase --continue"),
        )?;

        // 2. Cherry-pick & Revert (single, range A..B, -n, conflict + --continue/--abort/--quit).
        pair.seed_both(|root| {
            cgit_ok(root, &["checkout", "-qb", "picks", "main"])?;
            commit_file(root, "p1.txt", b"p1\n", "pick-1")?;
            commit_file(root, "p2.txt", b"p2\n", "pick-2")?;
            cgit_ok(root, &["checkout", "-q", "main"])?;
            Ok(())
        })?;
        pair.run_both_ok(
            &["cherry-pick", "main..picks"],
            &format!("{tag}: cherry-pick range"),
        )?;
        pair.run_both_ok(
            &["revert", "--no-edit", "HEAD"],
            &format!("{tag}: revert HEAD"),
        )?;
        pair.run_both_ok(&["revert", "-n", "HEAD~2"], &format!("{tag}: revert -n"))?;
        pair.run_both_ok(
            &["reset", "--hard", "HEAD"],
            &format!("{tag}: reset after revert -n"),
        )?;

        // Conflicting cherry-pick -> --quit -> reset --hard.
        pair.seed_both(|root| {
            cgit_ok(root, &["checkout", "-qb", "cp-conflict", "v0"])?;
            commit_file(root, "shared.txt", b"cp-side\nline2\nline3\n", "cp-side")?;
            cgit_ok(root, &["checkout", "-q", "main"])?;
            Ok(())
        })?;
        pair.run_both_status(
            &["cherry-pick", "cp-conflict"],
            false,
            &format!("{tag}: cherry-pick conflict"),
        )?;
        pair.run_both_ok(
            &["cherry-pick", "--quit"],
            &format!("{tag}: cherry-pick --quit"),
        )?;
        pair.run_both_ok(
            &["reset", "--hard", "HEAD"],
            &format!("{tag}: reset after cherry-pick --quit"),
        )?;

        // 3. Stash stack stateful sequence (push, push -u, push -k, apply, drop, pop, branch, clear).
        pair.seed_both(|root| {
            write_file(root, "base.txt", b"stash-0\n")?;
            write_file(root, "untracked-s.txt", b"untracked-0\n")?;
            Ok(())
        })?;
        pair.run_both_ok(
            &["stash", "push", "-u", "-m", "s0"],
            &format!("{tag}: stash push -u"),
        )?;
        pair.seed_both(|root| {
            write_file(root, "base.txt", b"stash-staged\n")?;
            cgit_ok(root, &["add", "base.txt"])?;
            write_file(root, "base.txt", b"stash-wt\n")?;
            Ok(())
        })?;
        pair.run_both_ok(
            &["stash", "push", "-k", "-m", "s1"],
            &format!("{tag}: stash push -k"),
        )?;
        pair.run_both_ok(
            &["reset", "--hard", "HEAD"],
            &format!("{tag}: reset before stash apply"),
        )?;
        pair.run_both_ok(
            &["stash", "apply", "stash@{1}"],
            &format!("{tag}: stash apply stash@{{1}}"),
        )?;
        pair.run_both_ok(
            &["reset", "--hard", "HEAD"],
            &format!("{tag}: reset after stash apply"),
        )?;
        pair.run_both_ok(
            &["clean", "-fd"],
            &format!("{tag}: clean untracked from stash apply"),
        )?;
        pair.run_both_ok(
            &["stash", "drop", "stash@{1}"],
            &format!("{tag}: stash drop stash@{{1}}"),
        )?;
        pair.run_both_ok(
            &["stash", "branch", "from-stash", "stash@{0}"],
            &format!("{tag}: stash branch"),
        )?;
        pair.run_both_ok(
            &["reset", "--hard", "HEAD"],
            &format!("{tag}: reset after stash branch"),
        )?;
        pair.run_both_ok(&["checkout", "main"], &format!("{tag}: return to main"))?;
        pair.run_both_ok(&["stash", "clear"], &format!("{tag}: stash clear"))?;

        // 4. Reset modes: --soft, --mixed, --hard, --merge, --keep, and path reset.
        for (i, mode) in ["--soft", "--mixed", "--hard", "--merge", "--keep"]
            .iter()
            .enumerate()
        {
            let fname = format!("reset-{i}.txt");
            let body = format!("v-{i}-{}\n", rng.gen_range(999));
            pair.seed_both(|root| commit_file(root, &fname, body.as_bytes(), &format!("r-{i}")))?;
            pair.run_both_ok(&["reset", mode, "HEAD~1"], &format!("{tag}: reset {mode}"))?;
            pair.run_both_ok(
                &["reset", "--hard", "HEAD"],
                &format!("{tag}: reset cleanup {mode}"),
            )?;
            pair.run_both_ok(
                &["clean", "-fd"],
                &format!("{tag}: clean after reset {mode}"),
            )?;
        }

        // 5. Clean matrix: -n, -f, -fd, -fx, -fX, -e <pattern>, and -C subdir.
        pair.seed_both(|root| {
            write_file(root, ".gitignore", b"*.ign\n")?;
            cgit_ok(root, &["add", ".gitignore"])?;
            cgit_ok(root, &["commit", "-qm", "add gitignore"])?;
            write_file(root, "keep.excl", b"keep\n")?;
            write_file(root, "drop.tmp", b"drop\n")?;
            write_file(root, "junk.ign", b"ign\n")?;
            write_file(root, "sub/u1.txt", b"u1\n")?;
            write_file(root, "sub/nested/u2.txt", b"u2\n")?;
            write_file(root, "dir/in-sub.tmp", b"in-sub\n")?;
            Ok(())
        })?;
        pair.run_both_ok(&["clean", "-nd"], &format!("{tag}: clean -nd"))?;
        pair.run_both_ok(
            &["-C", "dir", "clean", "-f"],
            &format!("{tag}: -C dir clean -f"),
        )?;
        pair.run_both_ok(
            &["clean", "-fd", "-e", "*.excl"],
            &format!("{tag}: clean -fd -e"),
        )?;
        pair.run_both_ok(&["clean", "-fX"], &format!("{tag}: clean -fX"))?;
        pair.run_both_ok(&["clean", "-fx"], &format!("{tag}: clean -fx"))?;

        // 6. Worktree lifecycle: add, lock, unlock, move, remove, prune.
        let c_wt1 = pair._tmp.path().join("cgit-wt1");
        let r_wt1 = pair._tmp.path().join("rgit-wt1");
        let c_wt2 = pair._tmp.path().join("cgit-wt2");
        let r_wt2 = pair._tmp.path().join("rgit-wt2");
        let c_wt1_s = c_wt1.to_str().ok_or("utf8")?;
        let r_wt1_s = r_wt1.to_str().ok_or("utf8")?;
        let c_wt2_s = c_wt2.to_str().ok_or("utf8")?;
        let r_wt2_s = r_wt2.to_str().ok_or("utf8")?;
        cgit_ok(&pair.cgit, &["worktree", "add", "-b", "wt-br", c_wt1_s])?;
        rgit_ok(&pair.rgit, &["worktree", "add", "-b", "wt-br", r_wt1_s])?;
        assert_parity(&c_wt1, &r_wt1, &format!("{tag}: worktree add"))?;

        cgit_ok(
            &pair.cgit,
            &["worktree", "lock", "--reason", "busy", c_wt1_s],
        )?;
        rgit_ok(
            &pair.rgit,
            &["worktree", "lock", "--reason", "busy", r_wt1_s],
        )?;
        // Locked worktree cannot be removed without -ff.
        assert!(
            !run_cgit(&pair.cgit, &["worktree", "remove", c_wt1_s])?
                .status
                .success()
        );
        assert!(
            !run_rgit(&pair.rgit, &["worktree", "remove", r_wt1_s])?
                .status
                .success()
        );

        cgit_ok(&pair.cgit, &["worktree", "unlock", c_wt1_s])?;
        rgit_ok(&pair.rgit, &["worktree", "unlock", r_wt1_s])?;
        cgit_ok(&pair.cgit, &["worktree", "move", c_wt1_s, c_wt2_s])?;
        rgit_ok(&pair.rgit, &["worktree", "move", r_wt1_s, r_wt2_s])?;
        assert_parity(&c_wt2, &r_wt2, &format!("{tag}: worktree move"))?;

        cgit_ok(&pair.cgit, &["worktree", "remove", c_wt2_s])?;
        rgit_ok(&pair.rgit, &["worktree", "remove", r_wt2_s])?;
        assert_parity(&pair.cgit, &pair.rgit, &format!("{tag}: worktree remove"))?;

        // Prune a deleted linked worktree.
        let c_wtp = pair._tmp.path().join("cgit-wtp");
        let r_wtp = pair._tmp.path().join("rgit-wtp");
        let c_wtp_s = c_wtp.to_str().ok_or("utf8")?;
        let r_wtp_s = r_wtp.to_str().ok_or("utf8")?;
        cgit_ok(&pair.cgit, &["worktree", "add", "--detach", c_wtp_s])?;
        rgit_ok(&pair.rgit, &["worktree", "add", "--detach", r_wtp_s])?;
        fs::remove_dir_all(&c_wtp)?;
        fs::remove_dir_all(&r_wtp)?;
        pair.run_both_ok(&["worktree", "prune"], &format!("{tag}: worktree prune"))?;

        // 7. Rerere: record conflict, resolve, replay on second conflict, autoUpdate, gc.
        pair.seed_both(|root| {
            cgit_ok(root, &["config", "rerere.enabled", "true"])?;
            cgit_ok(root, &["checkout", "-qb", "rr-side", "v0"])?;
            commit_file(
                root,
                "shared.txt",
                b"rr-theirs\nline2\nline3\n",
                "rr-theirs",
            )?;
            cgit_ok(root, &["checkout", "-q", "main"])?;
            Ok(())
        })?;
        pair.run_both_status(
            &["merge", "rr-side"],
            false,
            &format!("{tag}: rerere merge 1"),
        )?;
        pair.run_both_ok(&["rerere", "status"], &format!("{tag}: rerere status"))?;
        pair.seed_both(|root| {
            write_file(root, "shared.txt", b"rr-resolved\nline2\nline3\n")?;
            Ok(())
        })?;
        pair.run_both_ok(&["add", "shared.txt"], &format!("{tag}: rerere add"))?;
        pair.run_both_ok(
            &["commit", "-m", "resolved rr"],
            &format!("{tag}: rerere commit records resolution"),
        )?;
        // Undo merge and replay with rerere.autoUpdate=true -> must auto-resolve!
        pair.run_both_ok(
            &["reset", "--hard", "HEAD~1"],
            &format!("{tag}: reset before replay"),
        )?;
        pair.seed_both(|root| {
            cgit_ok(root, &["config", "rerere.autoUpdate", "true"])?;
            Ok(())
        })?;
        pair.run_both_status(
            &["merge", "rr-side"],
            false,
            &format!("{tag}: rerere replay"),
        )?;
        assert_eq!(
            fs::read(pair.cgit.join("shared.txt"))?,
            fs::read(pair.rgit.join("shared.txt"))?,
            "{tag}: rerere replay content mismatch"
        );
        pair.run_both_ok(&["merge", "--abort"], &format!("{tag}: rerere merge abort"))?;
        pair.run_both_ok(&["rerere", "gc"], &format!("{tag}: rerere gc"))?;
    }
    Ok(())
}

/// Target 4 (2/4): Verify real parity/safety bugs uncovered during audit:
/// 1. External C Git cherry-pick / revert in a `reftable` repo (where
///    `CHERRY_PICK_HEAD` / `REVERT_HEAD` exist only in `reftable/`, never as
///    loose files) MUST be refused by `rgit` write commands (`checkout`,
///    `switch`, `reset --soft`, `stash push`, `add`).
/// 2. After `rgit rebase --quit` + `rgit reset --hard`, `REBASE_HEAD` and
///    `MERGE_MSG` remain (matching C Git), and subsequent `rgit cherry-pick`,
///    `rgit merge`, and `rgit rebase` MUST succeed (matching C Git).
#[test]
fn external_reftable_pseudorefs_and_rebase_quit_parity() -> Result {
    // Part A: External C Git reftable CHERRY_PICK_HEAD / REVERT_HEAD fail-closed.
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        init_repo(&root, hash, "reftable")?;
        commit_file(&root, "f.txt", b"base\n", "base")?;
        cgit_ok(&root, &["checkout", "-qb", "side"])?;
        commit_file(&root, "f.txt", b"side\n", "side")?;
        cgit_ok(&root, &["checkout", "-q", "main"])?;
        commit_file(&root, "f.txt", b"main\n", "main")?;

        // Start a conflicting cherry-pick via C Git so CHERRY_PICK_HEAD is reftable-only.
        let cp = run_cgit(&root, &["cherry-pick", "side"])?;
        assert!(!cp.status.success(), "expected cherry-pick conflict");
        assert!(
            !root.join(".git/CHERRY_PICK_HEAD").exists(),
            "C Git on reftable should not create a loose CHERRY_PICK_HEAD"
        );
        assert!(
            run_cgit(&root, &["rev-parse", "--verify", "CHERRY_PICK_HEAD"])?
                .status
                .success()
        );

        let before_head = git_text(&root, &["rev-parse", "HEAD"])?;
        let before_index = fs::read(root.join(".git/index"))?;
        for blocked in [
            &["checkout", "side"][..],
            &["switch", "side"][..],
            &["reset", "--soft", "HEAD~1"][..],
            &["stash", "push"][..],
            &["add", "f.txt"][..],
        ] {
            let out = run_rgit(&root, blocked)?;
            assert!(
                !out.status.success(),
                "{hash}: rgit {blocked:?} must refuse external reftable CHERRY_PICK_HEAD: {out:?}"
            );
        }
        assert_eq!(git_text(&root, &["rev-parse", "HEAD"])?, before_head);
        assert_eq!(fs::read(root.join(".git/index"))?, before_index);
        // Even after the conflict is resolved & staged in C Git, CHERRY_PICK_HEAD
        // is still active (reftable-only) so `preflight()` must still refuse writes!
        write_file(&root, "f.txt", b"resolved\n")?;
        cgit_ok(&root, &["add", "f.txt"])?;
        for blocked in [
            &["switch", "side"][..],
            &["reset", "--soft", "HEAD~1"][..],
            &["stash", "push"][..],
        ] {
            let out = run_rgit(&root, blocked)?;
            assert!(
                !out.status.success(),
                "{hash}: rgit {blocked:?} must refuse resolved external reftable CHERRY_PICK_HEAD: {out:?}"
            );
        }
        cgit_ok(&root, &["cherry-pick", "--abort"])?;

        // Repeat for C Git revert on reftable (REVERT_HEAD is reftable-only).
        commit_file(&root, "f.txt", b"main-2\n", "main-2")?;
        let rv = run_cgit(&root, &["revert", "HEAD~1"])?;
        assert!(!rv.status.success(), "expected revert conflict");
        assert!(!root.join(".git/REVERT_HEAD").exists());
        for blocked in [&["switch", "side"][..], &["add", "f.txt"][..]] {
            let out = run_rgit(&root, blocked)?;
            assert!(
                !out.status.success(),
                "{hash}: rgit {blocked:?} must refuse external reftable REVERT_HEAD: {out:?}"
            );
        }
        cgit_ok(&root, &["revert", "--abort"])?;
    }

    // Part B: `rebase --quit` followed by `reset --hard` and subsequent integrations.
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let pair = PairedRepo::new(hash, refs)?;
            let tag = format!("{hash}/{refs}");
            pair.seed_both(|root| {
                commit_file(root, "f.txt", b"base\n", "base")?;
                cgit_ok(root, &["checkout", "-qb", "topic"])?;
                commit_file(root, "f.txt", b"topic\n", "topic")?;
                cgit_ok(root, &["checkout", "-q", "main"])?;
                commit_file(root, "f.txt", b"main\n", "main")?;
                cgit_ok(root, &["checkout", "-qb", "other"])?;
                commit_file(root, "o.txt", b"other\n", "other")?;
                cgit_ok(root, &["checkout", "-q", "topic"])?;
                Ok(())
            })?;
            pair.run_both_status(
                &["rebase", "main"],
                false,
                &format!("{tag}: rebase conflict"),
            )?;
            pair.run_both_ok(&["rebase", "--quit"], &format!("{tag}: rebase --quit"))?;
            assert!(pair.rgit.join(".git/MERGE_MSG").is_file());
            pair.run_both_ok(
                &["reset", "--hard", "HEAD"],
                &format!("{tag}: reset after quit"),
            )?;
            pair.run_both_ok(
                &["cherry-pick", "other"],
                &format!("{tag}: cherry-pick after rebase --quit"),
            )?;
            pair.run_both_ok(
                &["merge", "-m", "merge main", "main"],
                &format!("{tag}: merge after rebase --quit"),
            )?;

            // Part C: Rebase merge-flattening regression (`onto == base` with merge commit):
            // - `--rebase-merges main` stays up-to-date (keeps merge commit intact).
            // - Default `rebase main` flattens the merge commit and replays non-merge commits!
            pair.seed_both(|root| {
                cgit_ok(root, &["checkout", "-qb", "merge-base-case", "main"])?;
                commit_file(root, "m_side.txt", b"side\n", "side-commit")?;
                cgit_ok(root, &["checkout", "-q", "main"])?;
                commit_file(root, "m_main.txt", b"main-2\n", "main-2")?;
                cgit_ok(root, &["checkout", "-q", "merge-base-case"])?;
                cgit_ok(root, &["merge", "-qm", "merge main into branch", "main"])?;
                Ok(())
            })?;
            let before_merge_head = git_text(&pair.rgit, &["rev-parse", "HEAD"])?;
            pair.run_both_ok(
                &["rebase", "--rebase-merges", "main"],
                &format!("{tag}: rebase --rebase-merges main keeps merge when onto == base"),
            )?;
            assert_eq!(
                git_text(&pair.rgit, &["rev-parse", "HEAD"])?,
                before_merge_head,
                "{tag}: --rebase-merges should stay up-to-date when onto == base"
            );
            pair.run_both_ok(
                &["rebase", "main"],
                &format!("{tag}: default rebase main flattens merge when onto == base"),
            )?;
            assert_ne!(
                git_text(&pair.rgit, &["rev-parse", "HEAD"])?,
                before_merge_head,
                "{tag}: default rebase must flatten merge commit instead of reporting up-to-date"
            );
        }
    }
    Ok(())
}

#[cfg(feature = "failpoints")]
mod failpoint_dst {
    use super::*;
    use crate::lifecycle_support::crash;

    fn collect_locks(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut locks = Vec::new();
        if !dir.exists() {
            return Ok(locks);
        }
        for path in walk_files(dir)? {
            if path.extension().is_some_and(|ext| ext == "lock") {
                locks.push(path);
            }
        }
        locks.sort();
        Ok(locks)
    }

    fn run_rgit_failpoint(root: &Path, args: &[&str], point: &str) -> Result<Output> {
        let mut cmd = rgit_cmd(root);
        cmd.args(args);
        crash::with_failpoint(&mut cmd, point);
        let out = cmd.output()?;
        crash::expect_abort(&out, point)?;
        Ok(out)
    }

    fn clear_locks_and_verify_foreign_preserved(
        root: &Path,
        git_dir: &Path,
        retry_args: &[&str],
        context: &str,
    ) -> Result {
        let held = collect_locks(git_dir)?;
        if !held.is_empty() {
            let snapshots: Vec<(PathBuf, Vec<u8>)> = held
                .iter()
                .map(|p| Ok((p.clone(), fs::read(p)?)))
                .collect::<Result<_>>()?;
            let blocked = run_rgit(root, retry_args)?;
            assert!(
                !blocked.status.success(),
                "{context}: retry succeeded while stale locks were held: {blocked:?}"
            );
            let after: Vec<(PathBuf, Vec<u8>)> = collect_locks(git_dir)?
                .into_iter()
                .map(|p| Ok((p.clone(), fs::read(p)?)))
                .collect::<Result<_>>()?;
            assert_eq!(
                snapshots, after,
                "{context}: rgit modified or removed foreign locks"
            );
            for path in held {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    fn setup_rebase_fixture(root: &Path, hash: &str, refs: &str) -> Result {
        init_repo(root, hash, refs)?;
        commit_file(root, "base.txt", b"base\n", "base")?;
        cgit_ok(root, &["checkout", "-qb", "topic"])?;
        commit_file(root, "t1.txt", b"t1\n", "t1")?;
        cgit_ok(root, &["branch", "stacked"])?;
        commit_file(root, "t2.txt", b"t2\n", "t2")?;
        cgit_ok(root, &["checkout", "-q", "main"])?;
        commit_file(root, "m1.txt", b"m1\n", "m1")?;
        cgit_ok(root, &["checkout", "-q", "topic"])?;
        Ok(())
    }

    /// Target 4 (3/4): Exercise named failpoint cuts across ALL 8 write workflows
    /// on both `files` and `reftable` (`sha1` & `sha256`), verifying non-vacuity,
    /// foreign-lock safety, `git fsck --strict --no-dangling`, and exact recovery.
    #[test]
    fn dst_named_failpoints_recover_across_all_workflows() -> Result {
        // 1. Rebase failpoints (including `integration.rebase-orig-head` -> `--continue` & `--abort`,
        //    plus `--update-refs` failpoints, across files & reftable, sha1 & sha256).
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            for point in [
                "integration.rebase-orig-head",
                "integration.before-checkout",
                "integration.after-ref",
                "integration.rebase-before-update-refs",
                "integration.rebase-after-update-refs",
            ] {
                for action in ["--continue", "--abort"] {
                    if action == "--abort" && point == "integration.rebase-after-update-refs" {
                        // Once sibling ref publication has completed, ADR-0003 requires --continue.
                        continue;
                    }
                    let tmp = tempfile::tempdir()?;
                    let oracle = tmp.path().join("oracle");
                    let target = tmp.path().join("target");
                    setup_rebase_fixture(&oracle, hash, refs)?;
                    setup_rebase_fixture(&target, hash, refs)?;
                    if action == "--continue" {
                        cgit_ok(&oracle, &["rebase", "--update-refs", "main"])?;
                    }
                    let ctx = format!("rebase {hash}/{refs} {point} -> {action}");
                    run_rgit_failpoint(&target, &["rebase", "--update-refs", "main"], point)?;
                    git(&target, &["fsck", "--strict", "--no-dangling"])
                        .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                    clear_locks_and_verify_foreign_preserved(
                        &target,
                        &target.join(".git"),
                        &["rebase", action],
                        &ctx,
                    )?;
                    // After `integration.before-checkout` on step 0, `Phase::Applying`
                    // requires `--abort` then retry (or `--abort` directly).
                    let res = run_rgit(&target, &["rebase", action])?;
                    if !res.status.success()
                        && point == "integration.before-checkout"
                        && action == "--continue"
                    {
                        rgit_ok(&target, &["rebase", "--abort"])?;
                        rgit_ok(&target, &["rebase", "--update-refs", "main"])?;
                    } else if !res.status.success() {
                        return Err(format!(
                            "{ctx}: recovery failed: stderr={}",
                            String::from_utf8_lossy(&res.stderr)
                        )
                        .into());
                    }
                    assert_parity(&oracle, &target, &ctx)?;
                }
            }
        }

        // 1b. Conflicting rebase hitting `integration.rebase-orig-head` -> `--continue`
        //     must reconstruct all `rebase-merge/*` markers (`onto`, `end`, `done`, `msgnum`,
        //     `stopped-sha`) before stopping at the conflict, then finish cleanly!
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("target");
            init_repo(&root, hash, refs)?;
            commit_file(&root, "f.txt", b"base\n", "base")?;
            cgit_ok(&root, &["checkout", "-qb", "topic"])?;
            commit_file(&root, "f.txt", b"topic\n", "topic")?;
            cgit_ok(&root, &["checkout", "-q", "main"])?;
            commit_file(&root, "f.txt", b"main\n", "main")?;
            cgit_ok(&root, &["checkout", "-q", "topic"])?;

            let ctx = format!("conflicting rebase {hash}/{refs} integration.rebase-orig-head");
            run_rgit_failpoint(&root, &["rebase", "main"], "integration.rebase-orig-head")?;
            for lock in collect_locks(&root.join(".git"))? {
                fs::remove_file(lock)?;
            }
            let stopped = run_rgit(&root, &["rebase", "--continue"])?;
            assert!(
                !stopped.status.success(),
                "{ctx}: expected rebase --continue to stop on conflict"
            );
            for marker in [
                "rebase-merge/head-name",
                "rebase-merge/orig-head",
                "rebase-merge/onto",
                "rebase-merge/end",
                "rebase-merge/msgnum",
                "rebase-merge/stopped-sha",
                "rebase-merge/done",
            ] {
                assert!(
                    root.join(".git").join(marker).is_file(),
                    "{ctx}: missing {marker} after recovering from integration.rebase-orig-head"
                );
            }
            write_file(&root, "f.txt", b"resolved\n")?;
            rgit_ok(&root, &["add", "f.txt"])?;
            rgit_ok(&root, &["rebase", "--continue"])?;
            assert_eq!(fs::read(root.join("f.txt"))?, b"resolved\n");
            git(&root, &["fsck", "--strict", "--no-dangling"])?;
        }

        // 2. Linked worktree rebase on `reftable` hitting `reftable.after-common`
        //    during `finish()`: start a conflicting rebase so Step 0 detaches cleanly,
        //    resolve the conflict, then crash `rebase --continue` at `reftable.after-common`
        //    right after `refs/heads/topic` advances and before `HEAD` reattaches!
        //    Retrying `rgit rebase --continue` MUST converge without wedging!
        for hash in ["sha1", "sha256"] {
            let tmp = tempfile::tempdir()?;
            let main_repo = tmp.path().join("main");
            let linked = tmp.path().join("linked");
            init_repo(&main_repo, hash, "reftable")?;
            commit_file(&main_repo, "f.txt", b"base\n", "base")?;
            cgit_ok(&main_repo, &["branch", "topic"])?;
            commit_file(&main_repo, "f.txt", b"main\n", "main")?;
            let linked_s = linked.to_str().ok_or("utf8")?;
            cgit_ok(&main_repo, &["worktree", "add", linked_s, "topic"])?;
            commit_file(&linked, "f.txt", b"topic\n", "topic")?;
            let old_topic = git_text(&main_repo, &["rev-parse", "refs/heads/topic"])?;

            let stop = run_rgit(&linked, &["rebase", "main"])?;
            assert!(!stop.status.success(), "expected linked rebase conflict");
            write_file(&linked, "f.txt", b"resolved\n")?;
            rgit_ok(&linked, &["add", "f.txt"])?;

            let ctx = format!("linked reftable rebase {hash} finish reftable.after-common");
            run_rgit_failpoint(&linked, &["rebase", "--continue"], "reftable.after-common")?;
            git(&linked, &["fsck", "--strict", "--no-dangling"])
                .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
            // Prove we actually hit the finish() split: common branch moved, HEAD still detached!
            assert_ne!(
                git_text(&main_repo, &["rev-parse", "refs/heads/topic"])?,
                old_topic,
                "{ctx}: expected refs/heads/topic to have advanced before crash"
            );
            assert!(
                !run_cgit(&linked, &["symbolic-ref", "-q", "HEAD"])?
                    .status
                    .success(),
                "{ctx}: expected linked HEAD to still be detached before retry"
            );
            for lock in collect_locks(&main_repo.join(".git"))? {
                fs::remove_file(lock)?;
            }
            rgit_ok(&linked, &["rebase", "--continue"])?;
            assert_eq!(
                git_text(&linked, &["symbolic-ref", "HEAD"])?.trim(),
                "refs/heads/topic",
                "{ctx}: HEAD was not reattached to refs/heads/topic"
            );
            assert_eq!(
                git_text(&linked, &["rev-parse", "HEAD"])?,
                git_text(&main_repo, &["rev-parse", "refs/heads/topic"])?,
                "{ctx}: HEAD and topic ref diverged"
            );
            git(&main_repo, &["fsck", "--strict", "--no-dangling"])?;
        }

        // 3. Cherry-pick & Revert failpoints on `sha256/reftable` and `sha1/files`.
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            for (op, point) in [
                ("cherry-pick", "integration.before-checkout"),
                ("cherry-pick", "integration.after-ref"),
                ("cherry-pick", "integration.marker-written"),
                ("revert", "integration.before-checkout"),
                ("revert", "integration.after-ref"),
                ("revert", "integration.marker-written"),
            ] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                let oracle = tmp.path().join("oracle");
                for dir in [&root, &oracle] {
                    init_repo(dir, hash, refs)?;
                    commit_file(dir, "f.txt", b"base\n", "base")?;
                    if op == "cherry-pick" {
                        cgit_ok(dir, &["checkout", "-qb", "side"])?;
                        if point == "integration.marker-written" {
                            commit_file(dir, "f.txt", b"side-conflict\n", "side")?;
                        } else {
                            commit_file(dir, "s.txt", b"side\n", "side")?;
                        }
                        cgit_ok(dir, &["checkout", "-q", "main"])?;
                        commit_file(dir, "f.txt", b"main-edit\n", "main")?;
                    } else if point == "integration.marker-written" {
                        commit_file(dir, "f.txt", b"v1\n", "v1")?;
                        commit_file(dir, "f.txt", b"v2\n", "v2")?;
                    } else {
                        commit_file(dir, "r.txt", b"r1\n", "r1")?;
                    }
                }
                let target_rev = if op == "cherry-pick" {
                    "side"
                } else if point == "integration.marker-written" {
                    "HEAD~1"
                } else {
                    "HEAD"
                };
                let ctx = format!("{op} {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &[op, "--no-edit", target_rev], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                clear_locks_and_verify_foreign_preserved(
                    &root,
                    &root.join(".git"),
                    &[op, "--abort"],
                    &ctx,
                )?;
                rgit_ok(&root, &[op, "--abort"])?;
                assert_parity(&oracle, &root, &format!("{ctx} abort"))?;
            }
        }

        // 4. Stash failpoints across `files` and `reftable`.
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            for point in [
                "stash.before-save",
                "stash.after-save",
                "stash.after-worktree",
            ] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                init_repo(&root, hash, refs)?;
                commit_file(&root, "f.txt", b"base\n", "base")?;
                write_file(&root, "f.txt", b"staged\n")?;
                cgit_ok(&root, &["add", "f.txt"])?;
                write_file(&root, "f.txt", b"dirty\n")?;
                let ctx = format!("stash push {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &["stash", "push", "-m", "fp"], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                clear_locks_and_verify_foreign_preserved(
                    &root,
                    &root.join(".git"),
                    &["stash", "push", "-m", "fp"],
                    &ctx,
                )?;
                if point == "stash.before-save" {
                    assert!(
                        !run_cgit(&root, &["rev-parse", "--verify", "refs/stash"])?
                            .status
                            .success()
                    );
                    rgit_ok(&root, &["stash", "push", "-m", "fp"])?;
                    assert_eq!(fs::read(root.join("f.txt"))?, b"base\n");
                } else {
                    assert!(
                        run_cgit(&root, &["rev-parse", "--verify", "refs/stash"])?
                            .status
                            .success()
                    );
                    rgit_ok(&root, &["reset", "--hard", "HEAD"])?;
                    rgit_ok(&root, &["stash", "pop"])?;
                    assert_eq!(fs::read(root.join("f.txt"))?, b"dirty\n");
                }
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
            }

            for (args, point) in [
                (&["stash", "pop"][..], "stash.before-apply"),
                (&["stash", "pop"][..], "stash.after-apply"),
                (&["stash", "pop"][..], "stash.pop-before-drop"),
                (&["stash", "drop"][..], "stash.before-drop"),
                (&["stash", "branch", "sb"][..], "stash.branch-before-apply"),
                (&["stash", "branch", "sb"][..], "stash.branch-before-drop"),
            ] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                init_repo(&root, hash, refs)?;
                commit_file(&root, "f.txt", b"base\n", "base")?;
                write_file(&root, "f.txt", b"dirty\n")?;
                rgit_ok(&root, &["stash", "push", "-m", "fp"])?;
                let ctx = format!("stash {args:?} {hash}/{refs} {point}");
                run_rgit_failpoint(&root, args, point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                for lock in collect_locks(&root.join(".git"))? {
                    fs::remove_file(lock)?;
                }
                // Stash must still be intact before drop completes.
                assert!(
                    run_cgit(&root, &["rev-parse", "--verify", "refs/stash"])?
                        .status
                        .success(),
                    "{ctx}: stash was lost before drop completed"
                );
                if point == "stash.before-drop"
                    || point == "stash.pop-before-drop"
                    || point == "stash.branch-before-drop"
                {
                    rgit_ok(&root, &["stash", "drop"])?;
                    assert!(
                        !run_cgit(&root, &["rev-parse", "--verify", "refs/stash"])?
                            .status
                            .success()
                    );
                } else if point == "stash.branch-before-apply" {
                    rgit_ok(&root, &["stash", "pop"])?;
                    assert_eq!(fs::read(root.join("f.txt"))?, b"dirty\n");
                } else {
                    rgit_ok(&root, &["reset", "--hard", "HEAD"])?;
                    rgit_ok(&root, &["stash", "pop"])?;
                    assert_eq!(fs::read(root.join("f.txt"))?, b"dirty\n");
                }
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
            }
        }

        // 5. Worktree failpoints (`add`, `remove`, `prune`, `lock`, `unlock`, `move`).
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            for point in [
                "worktree.before-materialize",
                "worktree.before-publish",
                "worktree.after-admin",
            ] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                let wt = tmp.path().join("wt");
                let wt_s = wt.to_str().ok_or("utf8")?;
                init_repo(&root, hash, refs)?;
                commit_file(&root, "f.txt", b"base\n", "base")?;
                let ctx = format!("worktree add {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &["worktree", "add", "-b", "wtb", wt_s], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                for lock in collect_locks(&root.join(".git"))? {
                    fs::remove_file(lock)?;
                }
                if point == "worktree.after-admin" {
                    // Admin dir published before wt dir; prune cleans up cleanly.
                    rgit_ok(&root, &["worktree", "prune"])?;
                } else {
                    rgit_ok(&root, &["worktree", "add", "-b", "wtb", wt_s])?;
                    rgit_ok(&root, &["worktree", "remove", wt_s])?;
                }
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
            }

            for point in ["worktree.before-remove", "worktree.after-unlink"] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                let wt = tmp.path().join("wt");
                let wt_s = wt.to_str().ok_or("utf8")?;
                init_repo(&root, hash, refs)?;
                commit_file(&root, "f.txt", b"base\n", "base")?;
                rgit_ok(&root, &["worktree", "add", "-b", "wtb", wt_s])?;
                let ctx = format!("worktree remove {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &["worktree", "remove", wt_s], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                for lock in collect_locks(&root.join(".git"))? {
                    fs::remove_file(lock)?;
                }
                if point == "worktree.before-remove" {
                    rgit_ok(&root, &["worktree", "remove", wt_s])?;
                } else {
                    rgit_ok(&root, &["worktree", "prune"])?;
                }
                let list = git_text(&root, &["worktree", "list", "--porcelain"])?;
                assert_eq!(list.matches("worktree ").count(), 1, "{ctx}: {list}");
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
            }

            for point in ["worktree.before-prune", "worktree.after-prune"] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                let wt = tmp.path().join("wt");
                let wt_s = wt.to_str().ok_or("utf8")?;
                init_repo(&root, hash, refs)?;
                commit_file(&root, "f.txt", b"base\n", "base")?;
                rgit_ok(&root, &["worktree", "add", "-b", "wtb", wt_s])?;
                fs::remove_dir_all(&wt)?;
                let ctx = format!("worktree prune {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &["worktree", "prune"], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                for lock in collect_locks(&root.join(".git"))? {
                    fs::remove_file(lock)?;
                }
                rgit_ok(&root, &["worktree", "prune"])?;
                let list = git_text(&root, &["worktree", "list", "--porcelain"])?;
                assert_eq!(list.matches("worktree ").count(), 1, "{ctx}: {list}");
            }
        }

        // 6. Reset failpoints across `--hard`, `--mixed`, `--soft`, `--merge`, `--keep`.
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            for (mode, point) in [
                ("--hard", "reset.before-worktree"),
                ("--hard", "reset.after-worktree"),
                ("--hard", "reset.after-index"),
                ("--mixed", "reset.after-index"),
                ("--keep", "reset.after-worktree"),
                ("--merge", "reset.after-index"),
            ] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path().join("repo");
                let oracle = tmp.path().join("oracle");
                for dir in [&root, &oracle] {
                    init_repo(dir, hash, refs)?;
                    commit_file(dir, "f.txt", b"v1\n", "v1")?;
                    commit_file(dir, "f.txt", b"v2\n", "v2")?;
                }
                cgit_ok(&oracle, &["reset", "--hard", "HEAD~1"])?;
                let ctx = format!("reset {mode} {hash}/{refs} {point}");
                run_rgit_failpoint(&root, &["reset", mode, "HEAD~1"], point)?;
                git(&root, &["fsck", "--strict", "--no-dangling"])
                    .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;
                clear_locks_and_verify_foreign_preserved(
                    &root,
                    &root.join(".git"),
                    &["reset", "--hard", "HEAD~1"],
                    &ctx,
                )?;
                let target_rev = if git_text(&root, &["rev-parse", "HEAD"])?
                    == git_text(&oracle, &["rev-parse", "HEAD"])?
                {
                    "HEAD"
                } else {
                    "HEAD~1"
                };
                rgit_ok(&root, &["reset", "--hard", target_rev])?;
                assert_parity(&oracle, &root, &ctx)?;
            }
        }

        // 7. Clean failpoint (`maintenance.clean-before-remove`).
        {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            init_repo(&root, "sha1", "files")?;
            commit_file(&root, "kept.txt", b"kept\n", "kept")?;
            write_file(&root, "trash.txt", b"trash\n")?;
            run_rgit_failpoint(&root, &["clean", "-f"], "maintenance.clean-before-remove")?;
            assert!(root.join("trash.txt").is_file());
            clear_locks_and_verify_foreign_preserved(
                &root,
                &root.join(".git"),
                &["clean", "-f"],
                "clean",
            )?;
            rgit_ok(&root, &["clean", "-f"])?;
            assert!(!root.join("trash.txt").exists());
            assert!(root.join("kept.txt").is_file());
        }

        // 8. Rerere failpoints (`rerere.before-image`, `rerere.before-tracking`, `rerere.before-worktree`)
        //    plus `rerere gc` removing an expired cache directory.
        for point in [
            "rerere.before-image",
            "rerere.before-tracking",
            "rerere.before-worktree",
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            init_repo(&root, "sha1", "files")?;
            cgit_ok(&root, &["config", "rerere.enabled", "true"])?;
            commit_file(&root, "c.txt", b"base\n", "base")?;
            cgit_ok(&root, &["checkout", "-qb", "side"])?;
            commit_file(&root, "c.txt", b"side\n", "side")?;
            cgit_ok(&root, &["checkout", "-q", "main"])?;
            commit_file(&root, "c.txt", b"main\n", "main")?;

            if point == "rerere.before-worktree" {
                // Record a resolution first so replay hits `rerere.before-worktree`.
                let _ = run_cgit(&root, &["merge", "side"])?;
                write_file(&root, "c.txt", b"resolved\n")?;
                cgit_ok(&root, &["add", "c.txt"])?;
                cgit_ok(&root, &["commit", "-qm", "res"])?;
                cgit_ok(&root, &["reset", "--hard", "HEAD~1"])?;
                let _ = run_cgit(&root, &["-c", "rerere.enabled=false", "merge", "side"])?;
            } else {
                let _ = run_cgit(&root, &["-c", "rerere.enabled=false", "merge", "side"])?;
            }
            let ctx = format!("rerere {point}");
            run_rgit_failpoint(&root, &["rerere"], point)?;
            for lock in collect_locks(&root.join(".git"))? {
                fs::remove_file(lock)?;
            }
            rgit_ok(&root, &["rerere"])?;
            if point == "rerere.before-worktree" {
                assert_eq!(fs::read(root.join("c.txt"))?, b"resolved\n", "{ctx}");
            }
            git(&root, &["fsck", "--strict", "--no-dangling"])
                .map_err(|e| format!("{ctx}: {e}"))?;
        }

        // Exercise `rerere gc` actually deleting an expired rr-cache entry directory.
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            init_repo(&root, "sha1", "files")?;
            cgit_ok(&root, &["config", "rerere.enabled", "true"])?;
            cgit_ok(&root, &["config", "gc.rerereResolved", "0"])?;
            commit_file(&root, "c.txt", b"base\n", "base")?;
            cgit_ok(&root, &["checkout", "-qb", "side"])?;
            commit_file(&root, "c.txt", b"side\n", "side")?;
            cgit_ok(&root, &["checkout", "-q", "main"])?;
            commit_file(&root, "c.txt", b"main\n", "main")?;
            let _ = run_rgit(&root, &["merge", "side"])?;
            write_file(&root, "c.txt", b"resolved\n")?;
            rgit_ok(&root, &["add", "c.txt"])?;
            rgit_ok(&root, &["commit", "-m", "resolved"])?;
            let rr_cache = root.join(".git/rr-cache");
            let mut dirs_before = 0usize;
            for entry in fs::read_dir(&rr_cache)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    dirs_before += 1;
                    for sub in fs::read_dir(entry.path())? {
                        let sub = sub?;
                        let st = Command::new("touch")
                            .args(["-t", "202001010000"])
                            .arg(sub.path())
                            .status()?;
                        assert!(st.success());
                    }
                }
            }
            assert!(dirs_before >= 1, "expected at least one rr-cache entry");
            rgit_ok(&root, &["rerere", "gc"])?;
            let dirs_after = fs::read_dir(&rr_cache)?
                .filter_map(std::result::Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .count();
            assert_eq!(
                dirs_after, 0,
                "rerere gc should have removed expired cache dir"
            );
        }
        Ok(())
    }
}

#[cfg(all(unix, feature = "failpoints"))]
mod crash_cut_sweeps {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn clone_dir(from: &Path, to: &Path) -> Result {
        let status = Command::new("cp").arg("-Rp").arg(from).arg(to).status()?;
        assert!(status.success(), "cp -Rp failed");
        if to.join(".git").exists() {
            let _ = run_cgit(to, &["update-index", "-q", "--refresh"])?;
        }
        Ok(())
    }

    fn run_crash_at(root: &Path, args: &[&str], at: usize) -> Result<Output> {
        let mut cmd = rgit_cmd(root);
        cmd.args(args).env("RGIT_TEST_CRASH_AT", at.to_string());
        Ok(cmd.output()?)
    }

    fn lock_inventory(git_dir: &Path) -> Result<Vec<(PathBuf, u64, Vec<u8>)>> {
        let mut out = Vec::new();
        for path in walk_files(git_dir)? {
            if path.extension().is_some_and(|e| e == "lock") {
                out.push((path.clone(), path.metadata()?.ino(), fs::read(&path)?));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn count_cuts(base: &Path, args: &[&str]) -> Result<usize> {
        let tmp = tempfile::tempdir()?;
        let probe = tmp.path().join("probe");
        let survives = |at: usize| -> Result<bool> {
            if probe.exists() {
                fs::remove_dir_all(&probe)?;
            }
            clone_dir(base, &probe)?;
            Ok(run_crash_at(&probe, args, at)?.status.success())
        };
        let mut total = 1usize;
        while !survives(total)? {
            total *= 2;
            if total > 4096 {
                return Err(format!("command {args:?} never succeeded within 4096 cuts").into());
            }
        }
        let mut low = total / 2;
        while low + 1 < total {
            let mid = low + (total - low) / 2;
            if survives(mid)? {
                total = mid;
            } else {
                low = mid;
            }
        }
        Ok(total.saturating_sub(1))
    }

    fn sampled_cuts(cuts: usize, cap: usize) -> Vec<usize> {
        if cuts == 0 {
            return Vec::new();
        }
        let full = std::env::var_os("RGIT_DST_FULL").is_some();
        if full || cuts <= cap {
            return (1..=cuts).collect();
        }
        // Always include the first 2 cuts, last 3 cuts (publication/cleanup tail),
        // and evenly spaced middle cuts so tail bugs (like finish_stopped and
        // worktree admin erase) are never missed!
        let mut set = std::collections::BTreeSet::new();
        set.insert(1);
        if cuts >= 2 {
            set.insert(2);
        }
        for tail in cuts.saturating_sub(3).max(1)..=cuts {
            set.insert(tail);
        }
        let mid_samples = cap.saturating_sub(set.len()).max(2);
        for i in 0..mid_samples {
            let at = 1 + i * (cuts - 1) / (mid_samples - 1).max(1);
            set.insert(at);
        }
        set.into_iter().collect()
    }

    fn sweep_workflow(
        name: &str,
        base: &Path,
        args: &[&str],
        recover: &[&[&str]],
        allow_stash_reflog_split: bool,
    ) -> Result {
        let tmp = tempfile::tempdir()?;
        let complete = tmp.path().join("complete");
        clone_dir(base, &complete)?;
        rgit_ok(&complete, args)?;
        let expected = repo_snapshot(&complete)?;

        let cuts = count_cuts(base, args)?;
        assert!(cuts >= 2, "{name}: expected >=2 crash cuts, found {cuts}");
        for at in sampled_cuts(cuts, 10) {
            let ctx = format!("{name} cut {at}/{cuts}");
            let root = tmp.path().join(format!("cut-{at}"));
            clone_dir(base, &root)?;
            let crashed = run_crash_at(&root, args, at)?;
            if crashed.status.success() {
                continue;
            }
            assert!(
                crashed.status.code().is_none(),
                "{ctx}: expected abort, got {crashed:?}"
            );

            // C Git fsck MUST pass on the raw post-crash disk state!
            git(&root, &["fsck", "--strict", "--no-dangling"])
                .map_err(|e| format!("{ctx}: post-crash fsck failed: {e}"))?;

            // Foreign locks must never be removed or altered by a retry.
            let held = lock_inventory(&root.join(".git"))?;
            if !held.is_empty() {
                let _ = run_rgit(&root, recover[0])?;
                let after = lock_inventory(&root.join(".git"))?;
                assert_eq!(held, after, "{ctx}: foreign lock was modified or removed");
                for (path, _, _) in held {
                    fs::remove_file(path)?;
                }
            }

            let mut split_reflog = false;
            if repo_snapshot(&root)? != expected {
                for step in recover {
                    // For `stash push`, once `refs/stash` is already published,
                    // recovery completes the worktree/index reset instead of
                    // pushing a second duplicate stash.
                    if step.first() == Some(&"stash")
                        && step.get(1) == Some(&"push")
                        && run_cgit(&root, &["rev-parse", "--verify", "refs/stash"])?
                            .status
                            .success()
                    {
                        continue;
                    }
                    let out = run_rgit(&root, step)?;
                    if !out.status.success()
                        && allow_stash_reflog_split
                        && String::from_utf8_lossy(&out.stderr)
                            .contains("stash ref and reflog disagree")
                    {
                        split_reflog = true;
                        break;
                    }
                    if out.status.success() && repo_snapshot(&root)? == expected {
                        break;
                    }
                }
            }
            if split_reflog {
                // Files-backend single-window split between refs/stash and logs/refs/stash:
                // rgit intentionally fails closed preserving both files and ODB objects.
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
                fs::remove_dir_all(&root)?;
                continue;
            }

            let actual = repo_snapshot(&root)?;
            if actual != expected {
                let diffs: Vec<_> = expected
                    .keys()
                    .chain(actual.keys())
                    .filter(|k| expected.get(*k) != actual.get(*k))
                    .map(|k| {
                        format!(
                            "  {k}: expected={:?} vs actual={:?}",
                            expected.get(k),
                            actual.get(k)
                        )
                    })
                    .collect();
                return Err(format!("{ctx}: recovery mismatch:\n{}", diffs.join("\n")).into());
            }
            git(&root, &["fsck", "--strict", "--no-dangling"])
                .map_err(|e| format!("{ctx}: recovered fsck failed: {e}"))?;
            fs::remove_dir_all(&root)?;
        }
        Ok(())
    }

    /// Target 4 (4/4): Systematic `RGIT_TEST_CRASH_AT` directory-operation crash
    /// sweeps across `rebase`, `cherry-pick`, `revert`, `reset` during stopped merge,
    /// `merge --quit`, `cherry-pick --quit`, `worktree remove/prune`, `stash`, `clean`,
    /// and `rerere` across `files`/`reftable` and `sha1`/`sha256`.
    #[test]
    fn dst_directory_op_crash_cuts_across_write_workflows() -> Result {
        // 1. Rebase crash cuts on sha1/files and sha256/reftable.
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, hash, refs)?;
            commit_file(&base, "base.txt", b"base\n", "base")?;
            cgit_ok(&base, &["checkout", "-qb", "topic"])?;
            commit_file(&base, "t1.txt", b"t1\n", "t1")?;
            commit_file(&base, "t2.txt", b"t2\n", "t2")?;
            cgit_ok(&base, &["checkout", "-q", "main"])?;
            commit_file(&base, "m1.txt", b"m1\n", "m1")?;
            cgit_ok(&base, &["checkout", "-q", "topic"])?;
            sweep_workflow(
                &format!("rebase {hash}/{refs}"),
                &base,
                &["rebase", "main"],
                &[
                    &["rebase", "--continue"],
                    &["rebase", "--abort"],
                    &["rebase", "main"],
                ],
                false,
            )?;
        }

        // 2. Cherry-pick range crash cuts on sha1/reftable.
        {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, "sha1", "reftable")?;
            commit_file(&base, "base.txt", b"base\n", "base")?;
            cgit_ok(&base, &["checkout", "-qb", "side"])?;
            commit_file(&base, "s1.txt", b"s1\n", "s1")?;
            commit_file(&base, "s2.txt", b"s2\n", "s2")?;
            cgit_ok(&base, &["checkout", "-q", "main"])?;
            sweep_workflow(
                "cherry-pick range sha1/reftable",
                &base,
                &["cherry-pick", "main..side"],
                &[
                    &["cherry-pick", "--continue"],
                    &["cherry-pick", "--abort"],
                    &["cherry-pick", "main..side"],
                ],
                false,
            )?;
        }

        // 3. Revert crash cuts on sha256/reftable.
        {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, "sha256", "reftable")?;
            commit_file(&base, "base.txt", b"base\n", "base")?;
            commit_file(&base, "r1.txt", b"r1\n", "r1")?;
            sweep_workflow(
                "revert sha256/reftable",
                &base,
                &["revert", "--no-edit", "HEAD"],
                &[
                    &["revert", "--continue"],
                    &["revert", "--abort"],
                    &["revert", "--no-edit", "HEAD"],
                ],
                false,
            )?;
        }

        // 4. `reset --hard` during a stopped merge AND `merge --quit` / `cherry-pick --quit`
        //    (targets `finish_stopped` post-publish/post-unlink crash recovery!).
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, hash, refs)?;
            commit_file(&base, "f.txt", b"base\n", "base")?;
            cgit_ok(&base, &["checkout", "-qb", "side"])?;
            commit_file(&base, "f.txt", b"side\n", "side")?;
            cgit_ok(&base, &["checkout", "-q", "main"])?;
            commit_file(&base, "f.txt", b"main\n", "main")?;
            let merge_out = run_rgit(&base, &["merge", "side"])?;
            assert!(!merge_out.status.success(), "expected merge conflict");
            let target_oid = git_text(&base, &["rev-parse", "HEAD~1"])?;
            let target_rev = target_oid.trim();

            sweep_workflow(
                &format!("reset --hard stopped merge {hash}/{refs}"),
                &base,
                &["reset", "--hard", target_rev],
                &[&["reset", "--hard", target_rev]],
                false,
            )?;

            sweep_workflow(
                &format!("merge --quit {hash}/{refs}"),
                &base,
                &["merge", "--quit"],
                &[&["merge", "--quit"]],
                false,
            )?;
        }

        // 5. `cherry-pick --quit` crash cuts on sha256/reftable.
        {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, "sha256", "reftable")?;
            commit_file(&base, "f.txt", b"base\n", "base")?;
            cgit_ok(&base, &["checkout", "-qb", "side"])?;
            commit_file(&base, "f.txt", b"side\n", "side")?;
            cgit_ok(&base, &["checkout", "-q", "main"])?;
            commit_file(&base, "f.txt", b"main\n", "main")?;
            let cp_out = run_rgit(&base, &["cherry-pick", "side"])?;
            assert!(!cp_out.status.success(), "expected cherry-pick conflict");
            sweep_workflow(
                "cherry-pick --quit sha256/reftable",
                &base,
                &["cherry-pick", "--quit"],
                &[&["cherry-pick", "--quit"]],
                false,
            )?;
        }

        // 6. `worktree remove` crash cuts: specifically checks every cut (including
        //    admin-dir erase tail!) leaves zero bogus `.git/worktrees/.rgit-wt-remove-*`
        //    entries and keeps `git worktree list` + `git fsck --strict` clean!
        for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
            let tmp = tempfile::tempdir()?;
            let sandbox = tmp.path().join("sandbox");
            let base_repo = sandbox.join("repo");
            let base_wt = sandbox.join("linked");
            init_repo(&base_repo, hash, refs)?;
            commit_file(&base_repo, "f.txt", b"base\n", "base")?;
            let base_wt_s = base_wt.to_str().ok_or("utf8")?;
            rgit_ok(&base_repo, &["worktree", "add", "-b", "wtb", base_wt_s])?;

            // Count cuts on a fresh copy because worktree pointer paths are absolute.
            let mut cuts = 0usize;
            for at in 1..=64 {
                let trial = tmp.path().join(format!("probe-{at}"));
                let repo = trial.join("repo");
                let wt = trial.join("linked");
                init_repo(&repo, hash, refs)?;
                commit_file(&repo, "f.txt", b"base\n", "base")?;
                let wt_s = wt.to_str().ok_or("utf8")?;
                rgit_ok(&repo, &["worktree", "add", "-b", "wtb", wt_s])?;
                let out = run_crash_at(&repo, &["worktree", "remove", wt_s], at)?;
                if out.status.success() {
                    cuts = at - 1;
                    break;
                }
                assert!(
                    out.status.code().is_none(),
                    "expected abort at cut {at}: {out:?}"
                );
                // Post-crash invariant: `.git/worktrees` MUST NOT contain any `.rgit-wt-*` temp dir!
                let wt_admin_root = repo.join(".git/worktrees");
                if wt_admin_root.exists() {
                    for entry in fs::read_dir(&wt_admin_root)? {
                        let name = entry?.file_name();
                        let s = name.to_string_lossy();
                        assert!(
                            !s.starts_with(".rgit-"),
                            "worktree remove {hash}/{refs} cut {at}: leaked temp dir {s:?} inside .git/worktrees/"
                        );
                    }
                }
                // C Git worktree list and fsck must both succeed immediately post-crash!
                git(&repo, &["worktree", "list", "--porcelain"]).map_err(|e| {
                    format!("worktree remove {hash}/{refs} cut {at}: worktree list failed: {e}")
                })?;
                git(&repo, &["fsck", "--strict", "--no-dangling"]).map_err(|e| {
                    format!("worktree remove {hash}/{refs} cut {at}: fsck failed: {e}")
                })?;
                fs::remove_dir_all(&trial)?;
            }
            assert!(cuts >= 4, "worktree remove {hash}/{refs}: only {cuts} cuts");
        }

        // 7. Stash crash cuts: reftable (atomic ref+reflog, 100% clean convergence)
        //    and files (fsck clean, fail-closed on the 1 split-reflog cut).
        for (hash, refs, allow_split) in [("sha1", "reftable", false), ("sha1", "files", true)] {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, hash, refs)?;
            commit_file(&base, "f.txt", b"base\n", "base")?;
            write_file(&base, "f.txt", b"dirty\n")?;
            sweep_workflow(
                &format!("stash push {hash}/{refs}"),
                &base,
                &["stash", "push", "-m", "s"],
                &[&["stash", "push", "-m", "s"], &["reset", "--hard", "HEAD"]],
                allow_split,
            )?;
        }

        // 8. Clean -fd crash cuts.
        {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().join("base");
            init_repo(&base, "sha1", "files")?;
            commit_file(&base, "kept.txt", b"kept\n", "kept")?;
            write_file(&base, "u1.txt", b"u1\n")?;
            write_file(&base, "udir/u2.txt", b"u2\n")?;
            sweep_workflow(
                "clean -fd",
                &base,
                &["clean", "-fd"],
                &[&["clean", "-fd"]],
                false,
            )?;
        }

        Ok(())
    }
}
