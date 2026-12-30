//! PWR-1210/1211. Two independent checkouts per mode, one continuous
//! scenario. C Git observes both sides after writes (including raw commit IDs).
use crate::support::{Result, git, git_command, run_rgit_or_spawn};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn seed(root: &Path, sha256: bool) -> Result {
    let hash = if sha256 { "sha256" } else { "sha1" };
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "uploadpack.allowFilter", "true"])?;
    fs::create_dir(root.join("hidden"))?;
    fs::write(root.join("remove"), "remove\n")?;
    fs::write(root.join("move"), "move\n")?;
    for n in 0..6 {
        fs::write(root.join("file"), format!("content {n}\n"))?;
        fs::write(root.join("hidden/path"), format!("hidden {n}\n"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("step {n}")])?;
    }
    Ok(())
}

fn fixture(base: &Path, mode: &str, origin: &Path) -> Result<PathBuf> {
    fs::create_dir(base)?;
    let src = origin.to_str().ok_or("origin path")?;
    let mut args = vec!["clone", "-q"];
    match mode {
        "partial_tree_0" => args.push("--filter=tree:0"),
        "partial_blob_none" => args.push("--filter=blob:none"),
        "combined_partial_sparse_shallow" => {
            args.extend(["--filter=blob:none", "--sparse", "--depth=1"])
        }
        "shallow_depth4" => args.push("--depth=4"),
        "alternate_backed" => args.push("--shared"),
        _ => {}
    }
    let refs = if mode.ends_with("reftable") {
        "reftable"
    } else {
        "files"
    };
    let ref_format = format!("--ref-format={refs}");
    args.push(&ref_format);
    if mode != "alternate_backed" {
        args.push("--no-local");
    }
    args.extend([src, "clone"]);
    git(base, &args)?;
    let root = base.join("clone");
    let hash = if mode.starts_with("sha256") {
        "sha256"
    } else {
        "sha1"
    };
    assert_eq!(
        git(&root, &["rev-parse", "--show-ref-format"])?.stdout,
        format!("{refs}\n").as_bytes()
    );
    assert_eq!(
        git(&root, &["rev-parse", "--show-object-format"])?.stdout,
        format!("{hash}\n").as_bytes()
    );
    if mode.contains("shallow") {
        let depth = if mode == "shallow_depth4" {
            b"4\n"
        } else {
            b"1\n"
        };
        assert_eq!(git(&root, &["rev-list", "--count", "HEAD"])?.stdout, depth);
        assert!(root.join(".git/shallow").is_file());
    }
    if mode == "alternate_backed" {
        assert!(root.join(".git/objects/info/alternates").is_file());
    }
    if mode.contains("partial") {
        assert_promises(&root)?;
    }
    match mode {
        "linked_worktree" => {
            git(&root, &["worktree", "add", "-qb", "linked", "../linked"])?;
            return Ok(base.join("linked"));
        }
        "submodule_repo" => {
            git(
                &root,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    src,
                    "child",
                ],
            )?;
            git(&root, &["commit", "-qm", "add submodule"])?;
        }
        "sparse_cone_full" | "sparse_cone_si" => {
            let flag = if mode == "sparse_cone_si" {
                "--sparse-index"
            } else {
                "--no-sparse-index"
            };
            git(
                &root,
                &["sparse-checkout", "set", "--cone", flag, "visible"],
            )?;
        }
        "sparse_noncone" => {
            git(
                &root,
                &["sparse-checkout", "set", "--no-cone", "/*", "!/hidden/"],
            )?;
        }
        _ => {}
    }
    if mode.contains("sparse") {
        assert!(!root.join("hidden").exists());
        let files = git(&root, &["ls-files", "--sparse", "-v"])?;
        assert_eq!(
            files
                .stdout
                .split(|&b| b == b'\n')
                .any(|line| line == b"S hidden/"),
            mode == "sparse_cone_si"
        );
    }
    Ok(root)
}

fn assert_promises(repo: &Path) -> Result {
    let missing = git(repo, &["rev-list", "--objects", "--missing=print", "HEAD"])?;
    assert!(
        missing
            .stdout
            .split(|&b| b == b'\n')
            .any(|row| row.starts_with(b"?")),
        "partial history was materialized"
    );
    let mut markers = 0;
    for entry in fs::read_dir(repo.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "promisor") {
            assert!(path.with_extension("idx").is_file());
            assert!(path.with_extension("pack").is_file());
            markers += 1;
        }
    }
    assert!(markers > 0, "lost promisor packs");
    Ok(())
}

struct Pair {
    commands: BTreeSet<String>,
    reference: PathBuf,
    candidate: PathBuf,
}

impl Pair {
    fn new(base: &Path, mode: &str) -> Result<Self> {
        let origin = base.join("origin");
        fs::create_dir(&origin)?;
        seed(&origin, mode.starts_with("sha256"))?;
        Ok(Self {
            commands: BTreeSet::new(),
            reference: fixture(&base.join("reference"), mode, &origin)?,
            candidate: fixture(&base.join("candidate"), mode, &origin)?,
        })
    }

    fn both(&self) -> [&Path; 2] {
        [&self.reference, &self.candidate]
    }

    fn observe(&self, args: &[&str]) -> Result {
        let argv = [&["--no-optional-locks"][..], args].concat();
        let args = &argv;
        assert_eq!(
            git(&self.reference, args)?.stdout,
            git(&self.candidate, args)?.stdout,
            "{args:?}"
        );
        Ok(())
    }

    fn check(&mut self, args: &[&str], compare_output: bool) -> Result {
        let expected = git(&self.reference, args)?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C").arg(&self.candidate).args(args);
        for (key, value) in git_command(&self.candidate).get_envs() {
            if let Some(value) = value {
                cmd.env(key, value);
            } else {
                cmd.env_remove(key);
            }
        }
        let actual = run_rgit_or_spawn(&mut cmd, &[])?;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?}: {actual:?}"
        );
        if compare_output {
            assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        }
        self.commands.insert(args[0].to_owned());
        Ok(())
    }

    fn write(&mut self, args: &[&str]) -> Result {
        self.check(args, false)?;
        if matches!(
            args,
            ["update-index", "file"]
                | ["update-index", "--refresh"]
                | ["checkout-index", "-u", "file"]
        ) {
            let index = self.candidate.join(".git/index");
            let published = fs::read(&index)?;
            self.observe(&["ls-files", "--sparse", "-sv"])?;
            for root in self.both() {
                let debug = git(
                    root,
                    &["--no-optional-locks", "ls-files", "--debug", "--", "file"],
                )?;
                let stat = String::from_utf8(debug.stdout)?;
                let meta = fs::metadata(root.join("file"))?;
                let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH)?;
                assert!(
                    stat.contains(&format!("size: {}\t", meta.len())),
                    "{args:?}: {stat}"
                );
                assert!(
                    stat.contains(&format!("mtime: {}:", modified.as_secs())),
                    "{args:?}: {stat}"
                );
            }
            assert_eq!(published, fs::read(index)?);
        }
        self.observe(&["rev-parse", "HEAD"])?;
        self.observe(&["status", "--porcelain=v2", "--branch"])?;
        self.observe(&["ls-files", "-sv"])
    }
}

fn matrix(mode: &str) -> Result {
    let temp = tempfile::tempdir()?;
    let mut pair = Pair::new(temp.path(), mode)?;
    let branch = if mode == "linked_worktree" {
        "linked"
    } else {
        "main"
    };
    for repo in pair.both() {
        git(repo, &["tag", "before"])?;
        fs::write(repo.join("file"), "changed content\n")?;
    }
    let reads: [&[&str]; 15] = [
        &["status", "--porcelain"],
        &["diff", "--name-status"],
        &["log", "--format=%H %s"],
        &["rev-list", "HEAD"],
        &["rev-parse", "HEAD^{tree}"],
        &["show", "-s", "--format=%H %s", "HEAD"],
        &["branch", "--list"],
        &["tag", "--list"],
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        &["ls-files", "-v"],
        &["ls-tree", "HEAD"],
        &["cat-file", "-p", "HEAD"],
        &["blame", "--porcelain", "HEAD", "--", "file"],
        &["grep", "changed", "--", "file"],
        &["describe", "--tags", "HEAD"],
    ];
    for args in reads {
        pair.check(args, true)?;
    }

    if mode == "partial_tree_0" {
        // Fetch an old tree on demand, leaving other trees promised.
        pair.check(&["ls-tree", "HEAD~2"], true)?;
        pair.check(&["fsck"], false)?;
        pair.check(&["fsck", "--full"], false)?;
    }
    pair.write(&["restore", "file"])?;
    if mode.starts_with("sparse_") {
        for repo in pair.both() {
            fs::write(repo.join("file"), "staged content\n")?;
        }
        pair.write(&["update-index", "file"])?;
        for repo in pair.both() {
            fs::remove_file(repo.join("file"))?;
        }
        pair.write(&["checkout-index", "-u", "file"])?;
        pair.write(&["update-index", "--refresh"])?;
        pair.observe(&["ls-files", "--sparse", "-v"])?;
        for repo in pair.both() {
            assert_eq!(fs::read(repo.join("file"))?, b"staged content\n");
            git(repo, &["reset", "--hard", "HEAD"])?;
        }
    }
    for repo in pair.both() {
        git(repo, &["checkout", "-qb", "topic"])?;
        fs::write(repo.join("added"), "on topic\n")?;
    }
    pair.write(&["add", "added"])?;
    pair.write(&["rm", "remove"])?;
    pair.write(&["mv", "move", "moved"])?;
    pair.write(&["commit", "-m", "topic change"])?;
    pair.write(&["checkout", branch])?;
    pair.write(&["switch", "topic"])?;
    pair.write(&["reset", "--hard", "before"])?;
    for repo in pair.both() {
        fs::write(repo.join("side"), "side\n")?;
        git(repo, &["add", "side"])?;
        git(repo, &["commit", "-qm", "side"])?;
        git(repo, &["checkout", "-q", branch])?;
    }
    pair.write(&["merge", "--ff-only", "topic"])?;
    for repo in pair.both() {
        git(repo, &["checkout", "-qb", "other", "before"])?;
        fs::write(repo.join("pick"), "pick\n")?;
        git(repo, &["add", "pick"])?;
        git(repo, &["commit", "-qm", "pick"])?;
        git(repo, &["checkout", "-q", branch])?;
    }
    pair.write(&["cherry-pick", "other"])?;
    pair.write(&["revert", "--no-edit", "HEAD"])?;
    if mode.contains("sparse") {
        pair.observe(&["ls-files", "--sparse", "-v"])?;
        assert!(!pair.candidate.join("hidden").exists());
    }
    for repo in pair.both() {
        git(repo, &["checkout", "-q", "other"])?;
    }
    pair.write(&["rebase", "topic"])?;
    for repo in pair.both() {
        fs::write(repo.join("file"), "stash me\n")?;
    }
    // Limit the stash to the edited file in the populated superproject.
    if mode == "submodule_repo" {
        pair.write(&["stash", "push", "-m", "saved", "--", "file"])?;
        assert_eq!(fs::read(pair.candidate.join("child/file"))?, b"content 5\n");
        git(&pair.candidate.join("child"), &["fsck", "--full"])?;
    } else {
        pair.write(&["stash", "push", "-m", "saved"])?;
    }
    pair.observe(&["rev-parse", "refs/stash^{tree}"])?;
    pair.check(&["fsck"], false)?;
    pair.check(&["fsck", "--full"], false)?;
    pair.check(&["commit-graph", "write", "--reachable"], false)?;
    pair.check(&["commit-graph", "verify"], false)?;
    for repo in pair.both() {
        let common = git(repo, &["rev-parse", "--git-common-dir"])?;
        let graph = repo
            .join(String::from_utf8(common.stdout)?.trim())
            .join("objects/info/commit-graph");
        assert_eq!(graph.is_file(), !mode.contains("shallow"));
        git(repo, &["commit-graph", "verify"])?;
    }
    for args in [&["repack", "-ad"][..], &["gc"]] {
        // Give both commands a fresh reachable loose object to pack.
        for repo in pair.both() {
            git(repo, &["commit", "--allow-empty", "-qm", args[0]])?;
        }
        pair.check(args, false)?;
        pair.observe(&["show-ref"])?;
        for repo in pair.both() {
            let head = String::from_utf8(git(repo, &["rev-parse", "HEAD"])?.stdout)?;
            let (dir, file) = head.trim().split_at(2);
            let object = git(
                repo,
                &["rev-parse", "--git-path", &format!("objects/{dir}/{file}")],
            )?;
            assert!(
                !repo.join(String::from_utf8(object.stdout)?.trim()).exists(),
                "{args:?} left HEAD loose"
            );
            if mode.contains("partial") {
                assert_promises(repo)?;
            }
            git(repo, &["fsck", "--full"])?;
            git(repo, &["commit-graph", "verify"])?;
        }
    }
    // The plumbing probes supplement the 32 distinct matrix commands.
    pair.commands.remove("checkout-index");
    pair.commands.remove("update-index");
    assert_eq!(pair.commands.len(), 32, "{mode}: {:?}", pair.commands);
    Ok(())
}

macro_rules! modes {
    ($($mode:ident),+ $(,)?) => {
        const _: [&str; 14] = [$(stringify!($mode)),+];
        $(
            #[test]
            fn $mode() -> Result {
                matrix(stringify!($mode))
            }
        )+
    };
}

modes!(
    full_sha1_files,
    sha256_files,
    sha1_reftable,
    sha256_reftable,
    shallow_depth4,
    partial_blob_none,
    partial_tree_0,
    sparse_cone_full,
    sparse_cone_si,
    sparse_noncone,
    linked_worktree,
    alternate_backed,
    submodule_repo,
    combined_partial_sparse_shallow,
);

#[test]
fn shallow_boundary_replays_as_a_root() -> Result {
    let temp = tempfile::tempdir()?;
    let mut pair = Pair::new(temp.path(), "shallow_depth4")?;
    for repo in pair.both() {
        git(repo, &["checkout", "-qb", "boundary", "HEAD~3"])?;
    }
    pair.write(&["revert", "--no-edit", "boundary"])?;
    assert!(!pair.candidate.join("file").exists());
    pair.write(&["cherry-pick", "boundary~1"])?;
    assert_eq!(fs::read(pair.candidate.join("file"))?, b"content 2\n");
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_publication_preserves_sparse_index_and_promisor_graph() -> Result {
    use crate::lifecycle_support::crash::{expect_injected, with_failpoint};

    for (mode, args, path, point) in [
        (
            "sparse_cone_si",
            &["update-index", "file"][..],
            ".git/index",
            "update-index.before-publish",
        ),
        (
            "partial_tree_0",
            &["commit-graph", "write", "--reachable"],
            ".git/objects/info/commit-graph",
            "maintenance.graph-before-publish",
        ),
    ] {
        let temp = tempfile::tempdir()?;
        let mut pair = Pair::new(temp.path(), mode)?;
        for repo in pair.both() {
            if mode == "partial_tree_0" {
                git(repo, args)?;
                git(repo, &["commit", "-qm", "new tip", "--allow-empty"])?;
            } else {
                fs::write(repo.join("file"), "staged after retry\n")?;
            }
        }
        let before = fs::read(pair.candidate.join(path))?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C")
            .arg(&pair.candidate)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", pair.candidate.join("no-global-config"));
        with_failpoint(&mut cmd, &format!("{point}:error"));
        expect_injected(&cmd.output()?, point)?;
        assert_eq!(fs::read(pair.candidate.join(path))?, before);
        pair.check(args, false)?;
        pair.observe(&["ls-files", "--sparse", "-sv"])?;
        git(&pair.candidate, &["commit-graph", "verify"])?;
        git(&pair.candidate, &["fsck", "--full"])?;
    }
    Ok(())
}
