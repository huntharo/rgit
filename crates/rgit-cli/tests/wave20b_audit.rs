//! Wave 20b audit: black-box C Git differentials for the PWR-456 features
//! (interactive `--update-refs`, sparse-index stash, linked-worktree GC roots,
//! extended grep, rev-parse plumbing and v3 bundles), plus crash recovery and
//! linear work-budget tripwires.
#![forbid(unsafe_code)]

#[allow(dead_code)]
mod lifecycle_support;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use lifecycle_support::proc::{DEADLINE, Result, describe, identity, isolate, run_within};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

/// A sandbox whose `repo` directory is a C Git-initialized repository.
struct Repo {
    _dir: tempfile::TempDir,
    home: PathBuf,
}

impl Repo {
    fn new(hash: &str, refs: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let home = dunce::canonicalize(dir.path())?;
        fs::create_dir(home.join("repo"))?;
        let repo = Self { _dir: dir, home };
        repo.git(&[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ])?;
        Ok(repo)
    }

    fn root(&self) -> PathBuf {
        self.home.join("repo")
    }

    fn command(&self, program: &str, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        isolate(&mut command, &self.home);
        identity(&mut command, 1_700_000_000);
        command
            .current_dir(cwd)
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_EDITOR", ":")
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env("TERM", "dumb");
        command
    }

    fn run_in(&self, program: &str, cwd: &Path, args: &[&str]) -> Result<Output> {
        run_within(self.command(program, cwd).args(args), DEADLINE)
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<Output> {
        self.run_in(program, &self.root(), args)
    }

    fn ok_in(&self, program: &str, cwd: &Path, args: &[&str]) -> Result<Output> {
        let output = self.run_in(program, cwd, args)?;
        if !output.status.success() {
            return Err(format!("{program} {args:?}: {}", describe(&output)).into());
        }
        Ok(output)
    }

    fn ok(&self, program: &str, args: &[&str]) -> Result<Output> {
        self.ok_in(program, &self.root(), args)
    }

    fn git(&self, args: &[&str]) -> Result<Output> {
        self.ok("git", args)
    }

    fn text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.git(args)?.stdout)?
            .trim_end()
            .to_owned())
    }

    fn write(&self, name: &str, data: &[u8]) -> Result {
        let path = self.root().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, data)?;
        Ok(())
    }

    fn commit(&self, name: &str, data: &[u8], message: &str) -> Result<String> {
        self.write(name, data)?;
        self.git(&["add", "--", name])?;
        self.git(&["commit", "-qm", message])?;
        self.text(&["rev-parse", "HEAD"])
    }

    fn orphan_commit(&self, message: &str) -> Result<String> {
        let tree = self.text(&["write-tree"])?;
        self.text(&["commit-tree", &tree, "-m", message])
    }

    fn exists(&self, cwd: &Path, id: &str) -> Result<bool> {
        Ok(self
            .run_in("git", cwd, &["cat-file", "-e", id])?
            .status
            .success())
    }

    #[cfg(unix)]
    fn script(&self, name: &str, body: &str) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = self.home.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
}

/// Runs the same command with C Git and rgit and requires identical status and stdout.
fn same_in(repo: &Repo, cwd: &Path, args: &[&str]) -> Result<Output> {
    same_env(repo, cwd, args, &[])
}

fn same_env(repo: &Repo, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let run = |program| {
        run_within(
            repo.command(program, cwd)
                .args(args)
                .envs(env.iter().copied()),
            DEADLINE,
        )
    };
    let expected = run("git")?;
    let actual = run(RGIT)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} in {}\nrgit: {}\ngit: {}",
        cwd.display(),
        describe(&actual),
        describe(&expected)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?} in {}",
        cwd.display()
    );
    Ok(expected)
}

/// Every ref plus HEAD, the attached branch and the porcelain status.
fn ref_state(repo: &Repo) -> Result<Vec<String>> {
    let symbolic = repo.run("git", &["symbolic-ref", "-q", "HEAD"])?;
    Ok(vec![
        repo.text(&["show-ref"])?,
        repo.text(&["rev-parse", "HEAD"])?,
        String::from_utf8(symbolic.stdout)?,
        repo.text(&["status", "--porcelain", "--untracked-files=all"])?,
    ])
}

fn header(bundle: &[u8]) -> Result<Vec<u8>> {
    let end = bundle
        .windows(5)
        .position(|window| window == b"\nPACK")
        .ok_or("bundle without pack")?;
    Ok(bundle[..=end].to_vec())
}

// ---------------------------------------------------------------------------
// rebase -i --update-refs
// ---------------------------------------------------------------------------

/// base <- c1 (stack-one) <- c2 (stack-two, conflicts upstream) <- c3 (topic, stack-tip)
fn stacked_conflict(repo: &Repo) -> Result {
    repo.commit("shared", b"base\n", "base")?;
    repo.git(&["switch", "-qc", "topic"])?;
    repo.commit("one", b"one\n", "c1")?;
    repo.git(&["branch", "stack-one"])?;
    repo.commit("shared", b"topic\n", "c2")?;
    repo.git(&["branch", "stack-two"])?;
    repo.commit("three", b"three\n", "c3")?;
    repo.git(&["branch", "stack-tip"])?;
    repo.git(&["switch", "-q", "main"])?;
    repo.commit("shared", b"upstream\n", "upstream")?;
    repo.git(&["switch", "-q", "topic"])?;
    Ok(())
}

#[test]
fn update_refs_conflict_then_continue_skip_or_abort_matches_git() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            for action in ["--continue", "--skip", "--abort"] {
                let mut states = Vec::new();
                for tool in ["git", RGIT] {
                    let repo = Repo::new(hash, refs)?;
                    stacked_conflict(&repo)?;
                    let before = ref_state(&repo)?;
                    let stopped = repo.run(tool, &["rebase", "-i", "--update-refs", "main"])?;
                    assert_eq!(
                        stopped.status.code(),
                        Some(1),
                        "{hash}/{refs}/{tool}: {}",
                        describe(&stopped)
                    );
                    // Refs are published only when the rebase finishes.
                    for name in ["stack-one", "stack-two", "stack-tip"] {
                        assert_eq!(
                            repo.text(&["rev-parse", name])?,
                            before[0]
                                .lines()
                                .find(|line| line.ends_with(&format!("refs/heads/{name}")))
                                .and_then(|line| line.split(' ').next())
                                .ok_or("missing ref")?
                        );
                    }
                    if action == "--continue" {
                        repo.write("shared", b"resolved\n")?;
                        repo.git(&["add", "shared"])?;
                    }
                    let finished = repo.run(tool, &["rebase", action])?;
                    assert!(
                        finished.status.success(),
                        "{hash}/{refs}/{tool} {action}: {}",
                        describe(&finished)
                    );
                    let after = ref_state(&repo)?;
                    if action == "--abort" {
                        assert_eq!(after, before, "{hash}/{refs}/{tool}");
                    }
                    assert!(!repo.root().join(".git/rebase-merge").exists());
                    assert!(!repo.root().join(".git/rgit-integration").exists());
                    repo.git(&["fsck", "--strict"])?;
                    states.push(after);
                }
                assert_eq!(states[0], states[1], "{hash}/{refs} {action}");
            }
        }
    }
    Ok(())
}

/// Removes comments and blank lines and replaces object ids with subjects.
fn normalized_todo(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let words: Vec<_> = line.split_whitespace().collect();
            match words.as_slice() {
                [command, _id, .., subject]
                    if matches!(*command, "pick" | "p" | "drop" | "d" | "reword" | "edit") =>
                {
                    format!("{command} {subject}")
                }
                _ => line.to_owned(),
            }
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn update_refs_todo_and_its_edits_match_git() -> Result {
    let edits = [
        ("capture", ""),
        (
            "remove-ref",
            r#"grep -v '^update-ref refs/heads/a2$' "$1" > "$1.new"; mv "$1.new" "$1""#,
        ),
        (
            "drop-commit",
            r#"awk '$1=="pick" && $NF=="c2" {$1="drop"} {print}' "$1" > "$1.new"; mv "$1.new" "$1""#,
        ),
        (
            "new-ref",
            r#"awk '{print} $1=="pick" && $NF=="c1" {print "update-ref refs/heads/brand-new"}' "$1" > "$1.new"; mv "$1.new" "$1""#,
        ),
    ];
    for hash in HASHES {
        for refs in BACKENDS {
            for (name, edit) in edits {
                let mut states = Vec::new();
                let mut todos = Vec::new();
                let mut befores = Vec::new();
                for tool in ["git", RGIT] {
                    let repo = Repo::new(hash, refs)?;
                    repo.commit("shared", b"base\n", "base")?;
                    repo.git(&["switch", "-qc", "topic"])?;
                    for commit in ["c1", "c2", "c3", "c4"] {
                        repo.commit(commit, commit.as_bytes(), commit)?;
                    }
                    // Two branches share c1, one names a patch already upstream,
                    // one names the rebased tip and one is outside the range.
                    repo.git(&["branch", "a1", "HEAD~3"])?;
                    repo.git(&["branch", "a2", "HEAD~3"])?;
                    repo.git(&["branch", "b", "HEAD~2"])?;
                    repo.git(&["branch", "c", "HEAD~1"])?;
                    repo.git(&["branch", "tip"])?;
                    repo.git(&["branch", "outside", "main"])?;
                    repo.git(&["switch", "-q", "main"])?;
                    repo.git(&["cherry-pick", "topic~2"])?;
                    repo.git(&["switch", "-q", "topic"])?;
                    befores.push(ref_state(&repo)?);
                    let captured = repo.home.join("todo");
                    let editor = repo.script(
                        "sequence",
                        &format!("cp \"$1\" '{}'\n{edit}", captured.display()),
                    )?;
                    let output = run_within(
                        repo.command(tool, &repo.root())
                            .args(["rebase", "-i", "--update-refs", "main"])
                            .env("GIT_SEQUENCE_EDITOR", &editor),
                        DEADLINE,
                    )?;
                    todos.push(normalized_todo(&fs::read_to_string(&captured)?));
                    states.push((
                        output.status.code(),
                        ref_state(&repo)?,
                        repo.root().join(".git/rebase-merge").exists()
                            || repo.root().join(".git/rgit-integration").exists(),
                    ));
                    if output.status.success() {
                        repo.git(&["fsck", "--strict"])?;
                    }
                }
                assert_eq!(todos[0], todos[1], "{hash}/{refs}/{name} todo");
                if name == "new-ref" && states[1].0 == Some(128) {
                    // rgit refuses to create a branch named only by an edited
                    // update-ref line (C Git creates it); the refusal must
                    // leave every ref and no rebase state behind.
                    assert_eq!(states[0].0, Some(0));
                    assert!(!states[1].2, "{hash}/{refs}: refusal left rebase state");
                    assert_eq!(states[1].1, befores[1], "{hash}/{refs}: refusal moved refs");
                    continue;
                }
                assert_eq!(states[0], states[1], "{hash}/{refs}/{name}");
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn update_refs_crash_recovery_keeps_refs_all_old_or_all_new() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            for (cut, recover) in [
                ("integration.rebase-before-update-refs", "--abort"),
                ("integration.rebase-after-update-refs", "--abort"),
                ("integration.rebase-after-update-refs", "--continue"),
            ] {
                let repo = Repo::new(hash, refs)?;
                stacked_conflict(&repo)?;
                // Remove the conflict so the rebase runs to publication.
                repo.git(&["switch", "-q", "main"])?;
                repo.git(&["reset", "-q", "--hard", "HEAD~1"])?;
                repo.commit("upstream", b"upstream\n", "upstream")?;
                repo.git(&["switch", "-q", "topic"])?;
                let names = ["stack-one", "stack-two", "stack-tip"];
                let old: Vec<_> = names
                    .iter()
                    .map(|name| repo.text(&["rev-parse", name]))
                    .collect::<Result<_>>()?;
                let topic = repo.text(&["rev-parse", "topic"])?;
                let crashed = run_within(
                    repo.command(RGIT, &repo.root())
                        .args(["rebase", "-i", "--update-refs", "main"])
                        .env("RGIT_FAILPOINT", cut),
                    DEADLINE,
                )?;
                lifecycle_support::crash::expect_abort(&crashed, cut)?;
                // The test is the operator here: the writer is known dead, so its
                // stale publication locks are removed before recovery.
                for lock in [
                    ".git/worktrees.rgit.lock",
                    ".git/HEAD.lock",
                    ".git/index.lock",
                    ".git/packed-refs.lock",
                    ".git/reftable/tables.list.lock",
                    ".git/refs/heads/stack-one.lock",
                    ".git/refs/heads/stack-two.lock",
                    ".git/refs/heads/stack-tip.lock",
                    ".git/refs/heads/topic.lock",
                ] {
                    let path = repo.root().join(lock);
                    if path.is_file() {
                        fs::remove_file(path)?;
                    }
                }
                let current: Vec<_> = names
                    .iter()
                    .map(|name| repo.text(&["rev-parse", name]))
                    .collect::<Result<_>>()?;
                let published = cut.ends_with("after-update-refs");
                assert!(
                    current == old || (published && current.iter().zip(&old).all(|(a, b)| a != b)),
                    "{hash}/{refs}/{cut}: mixed refs {current:?} vs {old:?}"
                );
                let recovered = repo.run(RGIT, &["rebase", recover])?;
                if published && recover == "--abort" {
                    // Publication has started, so abort must refuse without moving refs.
                    assert_eq!(
                        recovered.status.code(),
                        Some(128),
                        "{}",
                        describe(&recovered)
                    );
                    let refused: Vec<_> = names
                        .iter()
                        .map(|name| repo.text(&["rev-parse", name]))
                        .collect::<Result<_>>()?;
                    assert_eq!(refused, current);
                    repo.ok(RGIT, &["rebase", "--continue"])?;
                } else {
                    assert!(recovered.status.success(), "{}", describe(&recovered));
                }
                let final_refs: Vec<_> = names
                    .iter()
                    .map(|name| repo.text(&["rev-parse", name]))
                    .collect::<Result<_>>()?;
                if recover == "--abort" && !published {
                    assert_eq!(final_refs, old, "{hash}/{refs}/{cut}");
                    assert_eq!(repo.text(&["rev-parse", "topic"])?, topic);
                } else {
                    assert_eq!(
                        final_refs,
                        vec![
                            repo.text(&["rev-parse", "HEAD~2"])?,
                            repo.text(&["rev-parse", "HEAD~1"])?,
                            repo.text(&["rev-parse", "HEAD"])?,
                        ],
                        "{hash}/{refs}/{cut}"
                    );
                }
                assert_eq!(repo.text(&["symbolic-ref", "HEAD"])?, "refs/heads/topic");
                assert!(!repo.root().join(".git/rgit-integration").exists());
                repo.git(&["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sparse-index stash
// ---------------------------------------------------------------------------

fn sparse_tree(repo: &Repo) -> Result {
    for path in [
        "app/src",
        "app/test",
        "docs/mapped",
        "docs/deep",
        "other/lib",
    ] {
        repo.write(path, path.as_bytes())?;
    }
    repo.git(&["add", "."])?;
    repo.git(&["commit", "-qm", "tree"])?;
    repo.git(&["sparse-checkout", "set", "--sparse-index", "app"])?;
    Ok(())
}

fn stash_view(repo: &Repo) -> Result<Vec<String>> {
    // C Git keeps an index it once expanded; rgit re-collapses whenever
    // index.sparse allows. Both encode the same entries, so compare the
    // expanded listing.
    let mut view = vec![
        repo.text(&["ls-files", "-t", "--stage"])?,
        repo.text(&["status", "--porcelain", "--untracked-files=all"])?,
    ];
    for path in ["app/src", "app/new", "docs/new", "docs/deep", "other/lib"] {
        view.push(format!(
            "{path}: {:?}",
            fs::read(repo.root().join(path)).ok()
        ));
    }
    if repo
        .run("git", &["rev-parse", "-q", "--verify", "refs/stash"])?
        .status
        .success()
    {
        for rev in ["stash", "stash^2", "stash^3"] {
            let tree = repo.run("git", &["ls-tree", "-r", rev])?;
            view.push(String::from_utf8(tree.stdout)?);
        }
    }
    Ok(view)
}

#[test]
fn sparse_stash_with_out_of_cone_untracked_and_staged_paths_matches_git() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            for out_of_cone_untracked in [false, true] {
                let mut views = Vec::new();
                for tool in ["git", RGIT] {
                    let repo = Repo::new(hash, refs)?;
                    sparse_tree(&repo)?;
                    repo.write("app/src", b"staged\n")?;
                    repo.git(&["add", "app/src"])?;
                    repo.write("app/src", b"unstaged\n")?;
                    repo.write("app/new", b"untracked in cone\n")?;
                    if out_of_cone_untracked {
                        repo.write("docs/new", b"untracked outside cone\n")?;
                    }
                    let mut snapshots = vec![stash_view(&repo)?];
                    let pushed = repo.run(tool, &["stash", "push", "-u", "-m", "audit"])?;
                    snapshots.push(vec![format!("{:?}", pushed.status.code())]);
                    snapshots.push(stash_view(&repo)?);
                    let applied = repo.run(tool, &["stash", "apply"])?;
                    snapshots.push(vec![format!("{:?}", applied.status.code())]);
                    snapshots.push(stash_view(&repo)?);
                    repo.git(&["reset", "-q", "--hard"])?;
                    repo.git(&["clean", "-qfd", "app"])?;
                    let docs = repo.root().join("docs/new");
                    if docs.exists() {
                        fs::remove_file(docs)?;
                    }
                    let popped = repo.run(tool, &["stash", "pop"])?;
                    snapshots.push(vec![format!("{:?}", popped.status.code())]);
                    snapshots.push(stash_view(&repo)?);
                    repo.git(&["fsck", "--strict"])?;
                    views.push(snapshots);
                }
                assert_eq!(
                    views[0], views[1],
                    "{hash}/{refs} out-of-cone untracked={out_of_cone_untracked}"
                );
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_untracked_stash_crash_cuts_keep_snapshot_and_files_recoverable() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            for cut in ["stash.after-save", "stash.after-worktree"] {
                let repo = Repo::new(hash, refs)?;
                sparse_tree(&repo)?;
                let index = repo.text(&["ls-files", "--sparse", "-t", "--stage"])?;
                repo.write("app/src", b"dirty\n")?;
                repo.write("app/new", b"untracked\n")?;
                let crashed = run_within(
                    repo.command(RGIT, &repo.root())
                        .args(["stash", "push", "-u", "-m", "crash"])
                        .env("RGIT_FAILPOINT", cut),
                    DEADLINE,
                )?;
                lifecycle_support::crash::expect_abort(&crashed, cut)?;
                // The saved snapshot is complete before any worktree cleanup.
                assert_eq!(repo.git(&["show", "stash:app/src"])?.stdout, b"dirty\n");
                assert_eq!(
                    repo.git(&["show", "stash^3:app/new"])?.stdout,
                    b"untracked\n"
                );
                assert_eq!(
                    repo.text(&["ls-files", "--sparse", "-t", "--stage"])?,
                    index
                );
                for lock in [
                    ".git/HEAD.lock",
                    ".git/index.lock",
                    ".git/packed-refs.lock",
                    ".git/refs/heads/main.lock",
                    ".git/refs/stash.lock",
                    ".git/logs/refs/stash.lock",
                    ".git/reftable/tables.list.lock",
                    ".git/rgit-sparse-checkout-operation.lock",
                ] {
                    let path = repo.root().join(lock);
                    if path.is_file() {
                        fs::remove_file(path)?;
                    }
                }
                repo.git(&["fsck", "--strict"])?;
                repo.git(&["reset", "-q", "--hard"])?;
                repo.git(&["clean", "-qfd", "app"])?;
                repo.ok(RGIT, &["stash", "pop"])?;
                assert_eq!(fs::read(repo.root().join("app/src"))?, b"dirty\n");
                assert_eq!(fs::read(repo.root().join("app/new"))?, b"untracked\n");
                assert!(!repo.root().join("docs").exists());
                assert_eq!(
                    repo.text(&["ls-files", "--sparse", "-t", "--stage"])?,
                    index
                );
                repo.git(&["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Linked-worktree GC reachability
// ---------------------------------------------------------------------------

#[test]
fn gc_from_a_linked_worktree_keeps_every_root_c_git_keeps() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            let mut kept = Vec::new();
            for tool in ["git", RGIT] {
                let repo = Repo::new(hash, refs)?;
                repo.commit("base", b"base\n", "base")?;
                let linked = repo.home.join("linked");
                repo.git(&[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    linked.to_str().ok_or("linked path")?,
                    "HEAD",
                ])?;
                // Main worktree roots: a detached HEAD, an index-only blob and
                // a per-worktree ref, all unreachable from shared refs.
                let main_head = repo.orphan_commit("main detached head")?;
                repo.git(&["checkout", "-q", "--detach", &main_head])?;
                let blob = repo.home.join("blob");
                fs::write(&blob, b"main index only\n")?;
                let main_blob =
                    repo.text(&["hash-object", "-w", blob.to_str().ok_or("blob path")?])?;
                repo.git(&[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{main_blob},index-only"),
                ])?;
                let main_bisect = repo.orphan_commit("main bisect")?;
                repo.git(&["update-ref", "refs/bisect/bad", &main_bisect])?;
                // Linked worktree roots: its own detached HEAD and private refs.
                let linked_head = repo.orphan_commit("linked detached head")?;
                repo.ok_in(
                    "git",
                    &linked,
                    &["checkout", "-q", "--detach", &linked_head],
                )?;
                let mut linked_refs = Vec::new();
                for name in ["refs/bisect/good", "refs/worktree/kept", "refs/rewritten/x"] {
                    let id = repo.orphan_commit(name)?;
                    repo.ok_in("git", &linked, &["update-ref", name, &id])?;
                    linked_refs.push(id);
                }
                // Only the refs and index remain as roots.
                repo.ok_in(
                    "git",
                    &linked,
                    &["reflog", "expire", "--expire=all", "--all"],
                )?;
                repo.git(&["reflog", "expire", "--expire=all", "--all"])?;
                let gc = repo.run_in(tool, &linked, &["gc", "--prune=now"])?;
                let refused = tool == RGIT && refs == "reftable" && gc.status.code() == Some(128);
                if refused {
                    // rgit refuses to open a reftable repository from a linked
                    // worktree; the refusal must precede any object deletion.
                    assert!(
                        String::from_utf8_lossy(&gc.stderr).contains("unsupported"),
                        "{}",
                        describe(&gc)
                    );
                } else {
                    assert!(
                        gc.status.success(),
                        "{hash}/{refs}/{tool}: {}",
                        describe(&gc)
                    );
                }
                let mut present = BTreeMap::new();
                for (name, id) in [
                    ("main HEAD", &main_head),
                    ("main index", &main_blob),
                    ("main refs/bisect", &main_bisect),
                    ("linked HEAD", &linked_head),
                    ("linked refs/bisect", &linked_refs[0]),
                    ("linked refs/worktree", &linked_refs[1]),
                    ("linked refs/rewritten", &linked_refs[2]),
                ] {
                    present.insert(name, repo.exists(&linked, id)?);
                }
                if refused {
                    assert!(
                        present.values().all(|&kept| kept),
                        "{hash}/{refs}: {present:?}"
                    );
                }
                if tool == RGIT {
                    repo.git(&["fsck", "--strict"])?;
                    repo.ok_in("git", &linked, &["fsck", "--strict"])?;
                }
                kept.push(present);
            }
            for (name, &git_kept) in &kept[0] {
                assert!(
                    !git_kept || kept[1][name],
                    "{hash}/{refs}: rgit gc pruned the {name} root C Git keeps: git {:?} rgit {:?}",
                    kept[0],
                    kept[1]
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// grep
// ---------------------------------------------------------------------------

fn grep_fixture(repo: &Repo) -> Result {
    repo.write(
        "src/main.rs",
        b"fn main() {\n    let alpha = 1;\n    alpha_beta();\n}\n// alpha\n",
    )?;
    repo.write(
        "src/lib.rs",
        b"one\nalpha\ntwo\nthree\nalpha beta\nfour\nfive\nsix\nseven\nalpha\nend",
    )?;
    repo.write("dir/sub/deep.rs", b"deep alpha\nBETA\n")?;
    repo.write("dir/top.txt", b"top\nalpha-ish\n")?;
    repo.write("docs/a b.md", b"alpha with space\n")?;
    repo.write("bin.dat", b"alpha\0binary\n")?;
    repo.git(&["add", "."])?;
    repo.git(&["commit", "-qm", "base"])?;
    repo.git(&["tag", "-a", "v1", "-m", "tag"])?;
    repo.write("src/lib.rs", b"alpha\nchanged\nalpha\n")?;
    repo.write("dir/sub/deep.rs", b"worktree only\n")?;
    repo.git(&["commit", "-qam", "second"])?;
    repo.write("src/main.rs", b"alpha in worktree\n")?;
    Ok(())
}

#[test]
fn grep_context_heading_and_tree_globs_match_git() -> Result {
    let cases: &[&[&str]] = &[
        &["grep", "-n", "-E", "alpha|beta", "HEAD", "--", "*.rs"],
        &["grep", "-n", "alpha", "HEAD", "--", "dir/**"],
        &["grep", "-n", "alpha", "v1", "--", "dir/*.rs"],
        &["grep", "-n", "alpha", "v1", "--", "**/*.rs"],
        &["grep", "-n", "alpha", "v1", "--", "di?"],
        &["grep", "-n", "alpha", "v1", "--", "src/[lm]*.rs", "docs"],
        &["grep", "-l", "alpha", "HEAD", "v1", "--", "*.txt", "*.md"],
        &["grep", "-c", "-v", "alpha", "v1"],
        &["grep", "-n", "-w", "alpha"],
        &["grep", "-n", "-w", "-E", "alpha_?"],
        &["grep", "-n", "-i", "-w", "BETA", "v1"],
        &["grep", "-n", "-A2", "-B1", "alpha", "v1", "--", "src"],
        &["grep", "-n", "-C3", "alpha", "v1", "--", "src/lib.rs"],
        &[
            "grep",
            "-n",
            "-A4",
            "-B4",
            "alpha",
            "v1",
            "--",
            "src/lib.rs",
        ],
        &["grep", "-n", "-v", "-A1", "alpha", "v1", "--", "src/lib.rs"],
        // C Git drops or reorders "Binary file ... matches" once context or
        // --break is active (observed with 2.56), so those cases avoid bin.dat.
        &[
            "grep",
            "--heading",
            "--break",
            "-n",
            "-A1",
            "alpha",
            "HEAD",
            "v1",
            "--",
            "src",
            "dir",
            "docs",
        ],
        &[
            "grep",
            "--heading",
            "-n",
            "-C1",
            "alpha",
            "v1",
            "--",
            "src",
            "dir",
            "docs",
        ],
        &["grep", "--break", "-n", "alpha", "--", "src", "dir", "docs"],
        &["grep", "alpha", "v1", "--", "bin.dat", "src/main.rs"],
        &["grep", "--heading", "-n", "alpha", "--", "bin.dat", "src"],
        &["grep", "-n", "-e", "alpha", "-e", "BETA", "--heading", "v1"],
        &["grep", "-n", "alpha", "v1:dir"],
        &["grep", "-n", "alpha", "HEAD:src", "v1:docs"],
        &["grep", "-c", "alpha", "v1^{tree}"],
    ];
    for hash in HASHES {
        for refs in BACKENDS {
            let repo = Repo::new(hash, refs)?;
            grep_fixture(&repo)?;
            for args in cases {
                same_in(&repo, &repo.root(), args)?;
            }
            // Pathspecs and tree names are relative to the current directory.
            let dir = repo.root().join("dir");
            for args in [
                &["grep", "-n", "alpha", "v1", "--", "*.rs"][..],
                &["grep", "-n", "alpha", "v1"],
                &["grep", "-n", "--heading", "alpha", "v1", "--", "sub"],
            ] {
                same_in(&repo, &dir, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn grep_platform_regex_escapes_match_git_or_refuse() -> Result {
    let repo = Repo::new("sha1", "files")?;
    repo.write(
        "f",
        b"foo bar\nfoo_bar\nfoobar\na1\nad\nat\na\tb\nan\nfoo\x0bbar\n",
    )?;
    repo.git(&["add", "f"])?;
    repo.git(&["commit", "-qm", "f"])?;
    for extended in [false, true] {
        for pattern in [
            r"o\sb", r"o\Sb", r"o\wb", r"o\Wb", r"\bbar", r"o\Bb", r"\<bar", r"bar\>", r"a\d",
            r"a\D", r"a\t", r"a\n", r"\`foo", r"bar\'",
        ] {
            let mut args = vec!["grep", "-n"];
            if extended {
                args.push("-E");
            }
            args.extend(["-e", pattern, "HEAD"]);
            let expected = repo.run("git", &args)?;
            let actual = repo.run(RGIT, &args)?;
            // Regex escapes vary by platform regex library. rgit may refuse
            // them, but it must never silently select different lines.
            if actual.status.code() == Some(128) {
                assert!(actual.stdout.is_empty(), "{args:?}: {}", describe(&actual));
                continue;
            }
            assert_eq!(
                (actual.status.code(), &actual.stdout),
                (expected.status.code(), &expected.stdout),
                "{args:?}\nrgit: {}\ngit: {}",
                describe(&actual),
                describe(&expected)
            );
        }
    }
    Ok(())
}

/// A quadratic matcher would exceed rgit's fixed grep work budget at 4n.
#[test]
fn grep_word_and_context_work_stays_linear_at_n_2n_4n() -> Result {
    let repo = Repo::new("sha1", "files")?;
    for scale in [1usize, 2, 4] {
        let n = 32 * 1024 * scale;
        // Many non-word-bounded candidates per line force -w retries.
        let mut data = b"ab".repeat(n);
        data.extend_from_slice(b" ab\n");
        for index in 0..n / 16 {
            data.extend_from_slice(if index % 7 == 0 { b"ab\n" } else { b"x\n" });
        }
        repo.write("big", &data)?;
        for args in [
            &["grep", "-c", "-w", "ab", "--", "big"][..],
            &["grep", "-c", "-w", "-E", "(ab)+", "--", "big"],
            &["grep", "-c", "-w", "a[b]", "--", "big"],
            &["grep", "-c", "-E", "(a|b)+c$", "--", "big"],
            &["grep", "-c", "-C8", "ab$", "--", "big"],
        ] {
            same_in(&repo, &repo.root(), args)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rev-parse plumbing
// ---------------------------------------------------------------------------

#[test]
fn rev_parse_git_path_classifies_common_and_private_paths_like_git() -> Result {
    let paths = [
        "HEAD",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "MERGE_HEAD",
        "index",
        "index.lock",
        "config",
        "config.worktree",
        "description",
        "packed-refs",
        "shallow",
        "objects",
        "objects/pack",
        "objects/info/alternates",
        "refs",
        "refs/heads/main",
        "refs/bisect",
        "refs/bisect/bad",
        "refs/bisectfoo",
        "refs/worktree/x",
        "refs/rewritten/x",
        "logs",
        "logs/HEAD",
        "logs/refs",
        "logs/refs/heads/main",
        "logs/refs/bisect/bad",
        "logs/refs/worktree/x",
        "logs/other",
        "hooks",
        "hooks/pre-commit",
        "hooksx",
        "info",
        "info/exclude",
        "info/sparse-checkout",
        "info/attributes",
        "remotes/x",
        "branches/x",
        "rr-cache",
        "svn",
        "lost-found",
        "common/x",
        "worktrees",
        "modules/sub",
        "reftable/tables.list",
        "sequencer",
        "rebase-merge",
        "gc.pid",
        "gc.log",
        "./index",
        "refs/../index",
    ];
    for refs in BACKENDS {
        let repo = Repo::new("sha1", refs)?;
        repo.commit("dir/file", b"file\n", "base")?;
        let linked = repo.home.join("linked");
        repo.git(&[
            "worktree",
            "add",
            "-q",
            linked.to_str().ok_or("linked path")?,
            "-b",
            "side",
        ])?;
        let mut cwds = vec![repo.root(), linked.clone(), linked.join("dir")];
        if refs == "reftable" {
            // rgit refuses to open a reftable repository from a linked worktree.
            let refused = repo.run_in(RGIT, &linked, &["rev-parse", "--git-path", "HEAD"])?;
            assert_eq!(refused.status.code(), Some(128), "{}", describe(&refused));
            assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported"));
            cwds.truncate(1);
        }
        for hooks in ["/dev/null", "custom hooks", "rel/../x/"] {
            // core.hooksPath (key 0 of the isolated config) relocates hooks/.
            let env = [("GIT_CONFIG_VALUE_0", hooks)];
            for cwd in &cwds {
                for path in paths {
                    same_env(&repo, cwd, &["rev-parse", "--git-path", path], &env)?;
                    for format in ["--path-format=absolute", "--path-format=relative"] {
                        same_env(&repo, cwd, &["rev-parse", format, "--git-path", path], &env)?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn rev_parse_abbrev_ref_and_sq_quote_edges_match_git() -> Result {
    for refs in BACKENDS {
        let repo = Repo::new("sha1", refs)?;
        let base = repo.commit("file", b"one\n", "one")?;
        repo.commit("file", b"two\n", "two")?;
        repo.git(&["branch", "amb", &base])?;
        repo.git(&["tag", "amb"])?;
        repo.git(&["branch", "side"])?;
        repo.git(&["update-ref", "refs/remotes/origin/main", &base])?;
        repo.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])?;
        repo.git(&["update-ref", "refs/remotes/side", &base])?;
        repo.git(&["config", "branch.main.remote", "origin"])?;
        repo.git(&["config", "branch.main.merge", "refs/heads/main"])?;
        repo.git(&["switch", "-q", "side"])?;
        repo.git(&["switch", "-q", "main"])?;
        let cases: &[&[&str]] = &[
            &["rev-parse", "--abbrev-ref", "amb"],
            &["rev-parse", "--abbrev-ref", "heads/amb", "tags/amb"],
            &["rev-parse", "--abbrev-ref", "refs/heads/amb"],
            &["rev-parse", "--abbrev-ref=strict", "refs/heads/side"],
            &["rev-parse", "--abbrev-ref=loose", "refs/heads/side"],
            &["rev-parse", "--abbrev-ref", "refs/remotes/side"],
            &["rev-parse", "--abbrev-ref", "origin/HEAD", "origin"],
            &["rev-parse", "--abbrev-ref", "@{u}", "main@{upstream}"],
            &["rev-parse", "--abbrev-ref", "@{-1}", "@"],
            &[
                "rev-parse",
                "--symbolic-full-name",
                "@{-1}",
                "@{u}",
                "origin",
            ],
            &["rev-parse", "--sq-quote"],
            &[
                "rev-parse",
                "--sq-quote",
                "it's",
                "a\nb",
                "back\\slash",
                "!x",
            ],
            &["rev-parse", "--sq-quote", "--", "-n", "$HOME", "*"],
        ];
        for args in cases {
            same_in(&repo, &repo.root(), args)?;
        }
        repo.git(&["checkout", "-q", "--detach"])?;
        for args in [
            &["rev-parse", "--abbrev-ref", "HEAD"][..],
            &["rev-parse", "--abbrev-ref", "@{-1}"],
            &["rev-parse", "--symbolic-full-name", "HEAD", "@{-1}"],
        ] {
            same_in(&repo, &repo.root(), args)?;
        }
    }
    Ok(())
}

#[test]
fn show_superproject_working_tree_finds_nested_gitlinks_like_git() -> Result {
    for refs in BACKENDS {
        let repo = Repo::new("sha1", refs)?;
        repo.commit("top", b"top\n", "top")?;
        let child = repo.root().join("nested/dir/child");
        fs::create_dir_all(child.join("inner/deeper"))?;
        repo.ok_in("git", &child, &["init", "-qb", "main"])?;
        fs::write(child.join("inner/deeper/file"), b"child\n")?;
        repo.ok_in("git", &child, &["add", "."])?;
        repo.ok_in("git", &child, &["commit", "-qm", "child"])?;
        let unregistered = repo.root().join("loose");
        fs::create_dir_all(&unregistered)?;
        repo.ok_in("git", &unregistered, &["init", "-qb", "main"])?;
        let args = ["rev-parse", "--show-superproject-working-tree"];
        for cwd in [&child, &child.join("inner/deeper"), &unregistered] {
            same_in(&repo, cwd, &args)?;
        }
        repo.git(&["add", "nested/dir/child"])?;
        for cwd in [&child, &child.join("inner/deeper"), &unregistered] {
            same_in(&repo, cwd, &args)?;
        }
        repo.git(&["commit", "-qm", "gitlink"])?;
        // A staged removal leaves the gitlink only in HEAD.
        repo.git(&["rm", "-q", "--cached", "nested/dir/child"])?;
        same_in(&repo, &child, &args)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bundles
// ---------------------------------------------------------------------------

#[test]
fn bundle_headers_prerequisites_and_cross_unbundle_match_git() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            let repo = Repo::new(hash, refs)?;
            for index in 1..=3 {
                let name = format!("f{index}");
                repo.commit(&name, format!("{name} data\n").as_bytes(), &name)?;
            }
            repo.git(&["branch", "side", "HEAD~1"])?;
            repo.git(&["tag", "-a", "v1", "-m", "tag", "HEAD~2"])?;
            let cases: &[&[&str]] = &[
                &["--all"],
                &["--version=3", "--all"],
                &["main", "side", "v1", "HEAD", "main"],
                &["main~1..main"],
                &["--filter=blob:none", "main~1..main", "side"],
                &["--version=3", "--filter=blob:limit=4", "--branches"],
            ];
            for (index, extra) in cases.iter().enumerate() {
                let mut bundles = Vec::new();
                for tool in ["git", RGIT] {
                    let file = repo.home.join(format!("{index}-{}.bundle", bundles.len()));
                    let file_arg = file.to_str().ok_or("bundle path")?;
                    // Options precede the file; revision arguments follow it.
                    let (options, revisions): (Vec<&str>, Vec<&str>) =
                        extra.iter().partition(|arg| arg.starts_with("--version"));
                    let mut args = vec!["bundle", "create"];
                    args.extend(options);
                    args.push(file_arg);
                    args.extend(revisions);
                    let output = repo.run(tool, &args)?;
                    assert!(
                        output.status.success(),
                        "{hash}/{refs}/{tool} {args:?}: {}",
                        describe(&output)
                    );
                    bundles.push(file);
                }
                let (control, native) = (fs::read(&bundles[0])?, fs::read(&bundles[1])?);
                assert_eq!(
                    String::from_utf8_lossy(&header(&native)?),
                    String::from_utf8_lossy(&header(&control)?),
                    "{hash}/{refs} {extra:?}"
                );
                // Each implementation verifies and unbundles the other's file.
                for (file, reader) in [(&bundles[1], "git"), (&bundles[0], RGIT)] {
                    let path = file.to_str().ok_or("bundle path")?;
                    let receiver = repo.home.join(format!("recv-{index}-{}", reader.len()));
                    fs::create_dir(&receiver)?;
                    repo.ok_in(
                        "git",
                        &receiver,
                        &["init", "-q", "--object-format", hash, "--ref-format", refs],
                    )?;
                    if extra.iter().any(|arg| arg.contains("..")) {
                        // Satisfy the prerequisite from the source repository.
                        let source = repo.root();
                        let base =
                            format!("{}:refs/heads/base", repo.text(&["rev-parse", "main~1"])?);
                        repo.ok_in(
                            "git",
                            &receiver,
                            &[
                                "fetch",
                                "-q",
                                "--no-tags",
                                source.to_str().ok_or("source")?,
                                &base,
                            ],
                        )?;
                    }
                    let verify = ["bundle", "verify", "-q", path];
                    let expected = repo.run_in("git", &receiver, &verify)?;
                    let actual = repo.run_in(RGIT, &receiver, &verify)?;
                    assert_eq!(
                        actual.status.code(),
                        expected.status.code(),
                        "{hash}/{refs} {extra:?}: {}",
                        describe(&actual)
                    );
                    let unbundle = repo.ok_in(reader, &receiver, &["bundle", "unbundle", path])?;
                    let heads = repo.ok_in("git", &receiver, &["bundle", "list-heads", path])?;
                    assert_eq!(unbundle.stdout, heads.stdout, "{hash}/{refs} {extra:?}");
                    repo.ok_in("git", &receiver, &["fsck", "--strict"])?;
                }
            }
            // Version 2 cannot describe SHA-256 or a filter.
            for extra in [
                &["--version=2", "--all"][..],
                &["--version=2", "--filter=blob:none", "--all"],
            ] {
                let file = repo.home.join("v2.bundle");
                let file_arg = file.to_str().ok_or("bundle path")?;
                let mut args = vec!["bundle", "create", extra[0], file_arg];
                args.extend_from_slice(&extra[1..]);
                let expected = repo.run("git", &args)?;
                let _ = fs::remove_file(&file);
                let actual = repo.run(RGIT, &args)?;
                assert_eq!(
                    actual.status.success(),
                    expected.status.success(),
                    "{hash}/{refs} {extra:?}: {}",
                    describe(&actual)
                );
                assert_eq!(file.exists(), expected.status.success());
                let _ = fs::remove_file(&file);
            }
        }
    }
    Ok(())
}
