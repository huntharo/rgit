//! PWR-551: proactive verification of the Wave 22-24 features at their
//! seams: split index and UNTR, pathspec magic, GDA2/split commit-graphs and
//! MIDX bitmaps, rerere with merge strategies and conflict styles, combined
//! conflict diffs, and push/alternates/branch-copy transport. Each finding
//! test failed before its fix and compares rgit with black-box C Git across
//! SHA-1/SHA-256 and files/reftable fixtures.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::path::Path;
use std::process::Output;

use support::{Result, git, git_command, rgit};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = git_command(root).args(&args).output()?;
    if output.status.success() {
        // rgit reads its identity from the repository, not the test env.
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        // No detached C Git auto-maintenance racing rgit's writes.
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "gc.auto", "0"])?;
        return Ok(true);
    }
    if refs == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{refs}: C Git lacks reftable fixtures");
        return Ok(false);
    }
    Err(format!("git {args:?}: {output:?}").into())
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn commit_all(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", subject])?;
    Ok(())
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

/// Run `args` with rgit and C Git in `root` and require the same exit
/// status and stdout.
fn same_output(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label} {args:?}\nrgit: {}\ngit: {}",
        text(&actual),
        text(&expected)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{label} {args:?}"
    );
    Ok(())
}

/// Two identical repositories built by `build`: one for C Git, one for rgit.
/// Fixed author and committer dates make their object IDs identical.
fn twin(
    hash: &str,
    refs: &str,
    build: impl Fn(&Path) -> Result,
) -> Result<Option<(tempfile::TempDir, tempfile::TempDir)>> {
    let expected = tempfile::tempdir()?;
    let actual = tempfile::tempdir()?;
    for root in [expected.path(), actual.path()] {
        if !init(root, hash, refs)? {
            return Ok(None);
        }
        build(root)?;
    }
    Ok(Some((expected, actual)))
}

// ---------------------------------------------------------------------------
// PWR-483 / PWR-490: conflict regions, rerere identity and replay
// ---------------------------------------------------------------------------

/// Each file holds two edits that both sides change differently, separated
/// by the listed base lines. `TWO` is changed by ours only and `ONE` by
/// theirs only; `Q R S T` are lines both sides add inside one region.
const CONFLICT_GAPS: [(&str, &[&str]); 9] = [
    ("gap1", &["c"]),
    ("gap3", &["c", "d", "e"]),
    ("gap4", &["c", "d", "e", "f"]),
    ("blank3", &["", "", ""]),
    ("punct4", &["}", "}", "}", "}"]),
    ("ours-edit", &["c", "TWO"]),
    ("theirs-edit", &["c", "ONE", "d"]),
    ("shared3", &["@3"]),
    ("shared4", &["@4"]),
];

fn conflict_side(gap: &[&str], side: &str) -> String {
    let mut text = String::from("a\n");
    let shared = match gap {
        ["@3"] => 3,
        ["@4"] => 4,
        _ => 0,
    };
    if shared > 0 {
        // One conflicting region whose sides share middle lines.
        if side != "base" {
            text.push_str(&format!("X-{side}\n"));
            for line in &["Q", "R", "S", "T"][..shared] {
                text.push_str(&format!("{line}\n"));
            }
            text.push_str(&format!("Y-{side}\n"));
        } else {
            text.push_str("X\nY\n");
        }
        text.push_str("z\n");
        return text;
    }
    let mark = |line: &str| match side {
        "base" => line.to_owned(),
        _ => format!("{line}-{side}"),
    };
    text.push_str(&format!("{}\n", mark("X")));
    for &line in gap {
        let changed = (line == "TWO" && side == "m") || (line == "ONE" && side == "t");
        text.push_str(if changed { "edited-" } else { "" });
        text.push_str(&format!("{line}\n"));
    }
    text.push_str(&format!("{}\nz\n", mark("Y")));
    text
}

fn conflict_fixture(root: &Path) -> Result {
    git(root, &["config", "rerere.enabled", "true"])?;
    let write = |side: &str| -> Result {
        for (name, gap) in CONFLICT_GAPS {
            fs::write(root.join(name), conflict_side(gap, side))?;
        }
        Ok(())
    };
    write("base")?;
    commit_all(root, "base")?;
    git(root, &["checkout", "-q", "-b", "topic"])?;
    write("t")?;
    commit_all(root, "topic")?;
    git(root, &["checkout", "-q", "main"])?;
    write("m")?;
    commit_all(root, "main")?;
    Ok(())
}

fn merge_rr(root: &Path) -> Result<String> {
    Ok(String::from_utf8(fs::read(root.join(".git/MERGE_RR"))?)?.replace('\0', "\n"))
}

/// Finding W25B-1: the merge engine behind `merge`, `cherry-pick`, `revert`
/// and `rebase` kept every conflict separate. C Git's default conflict style
/// splits a conflict at lines both sides share, then joins conflicts that at
/// most three shared lines (and no clean change) separate. rgit wrote two
/// marker groups where Git wrote one, so the conflict text differed and
/// rerere computed a different conflict ID, which broke `rr-cache`
/// interchange with C Git.
#[test]
fn merge_and_cherry_pick_join_near_conflicts_like_c_git() -> Result {
    for (hash, refs) in MATRIX {
        let Some((expected, actual)) = twin(hash, refs, conflict_fixture)? else {
            continue;
        };
        let (expected, actual) = (expected.path(), actual.path());
        for command in [&["merge", "topic"][..], &["cherry-pick", "topic"]] {
            let oracle = git_command(expected).args(command).output()?;
            let ours = rgit(actual, command)?;
            assert_eq!(oracle.status.code(), Some(1), "{}", text(&oracle));
            assert_eq!(
                ours.status.code(),
                oracle.status.code(),
                "{hash}/{refs} {command:?}: {}",
                text(&ours)
            );
            for (name, _) in CONFLICT_GAPS {
                assert_eq!(
                    String::from_utf8(fs::read(actual.join(name))?)?,
                    String::from_utf8(fs::read(expected.join(name))?)?,
                    "{hash}/{refs} {command:?} {name}"
                );
            }
            // rerere names each conflict by the same ID as C Git.
            assert_eq!(
                merge_rr(actual)?,
                merge_rr(expected)?,
                "{hash}/{refs} {command:?}"
            );
            git(expected, &["reset", "-q", "--hard"])?;
            git(actual, &["reset", "-q", "--hard"])?;
            for root in [expected, actual] {
                let _ = fs::remove_file(root.join(".git/MERGE_RR"));
                let _ = fs::remove_dir_all(root.join(".git/rr-cache"));
                let _ = fs::remove_dir_all(root.join(".git/sequencer"));
                let _ = fs::remove_file(root.join(".git/CHERRY_PICK_HEAD"));
            }
        }
    }
    Ok(())
}

/// Finding W25B-1 (rerere replay): a resolution C Git recorded for a file
/// with nearby conflicts is replayed by rgit's merge, and the reverse.
#[test]
fn rerere_resolutions_replay_across_c_git_and_rgit() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        conflict_fixture(root)?;
        let resolved = "a\nRESOLVED\nz\n";
        // C Git records a resolution of every conflicted file.
        let merged = git_command(root).args(["merge", "topic"]).output()?;
        assert!(!merged.status.success(), "{}", text(&merged));
        for (name, _) in CONFLICT_GAPS {
            fs::write(root.join(name), resolved)?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["rerere"])?;
        git(root, &["reset", "-q", "--hard"])?;

        // rgit replays it.
        let merged = rgit(root, &["merge", "topic"])?;
        assert_eq!(merged.status.code(), Some(1), "{}", text(&merged));
        for (name, _) in CONFLICT_GAPS {
            assert_eq!(
                fs::read_to_string(root.join(name))?,
                resolved,
                "{hash}/{refs} {name}: {}",
                text(&merged)
            );
        }
        git(root, &["reset", "-q", "--hard"])?;
        let _ = fs::remove_dir_all(root.join(".git/rr-cache"));

        // rgit records, C Git replays.
        let merged = rgit(root, &["merge", "topic"])?;
        assert_eq!(merged.status.code(), Some(1), "{}", text(&merged));
        for (name, _) in CONFLICT_GAPS {
            fs::write(root.join(name), resolved)?;
        }
        let recorded = rgit(root, &["rerere"])?;
        assert!(recorded.status.success(), "{}", text(&recorded));
        git(root, &["reset", "-q", "--hard"])?;
        let merged = git_command(root).args(["merge", "topic"]).output()?;
        assert!(!merged.status.success(), "{}", text(&merged));
        for (name, _) in CONFLICT_GAPS {
            assert_eq!(
                fs::read_to_string(root.join(name))?,
                resolved,
                "{hash}/{refs} {name}: C Git did not replay the rgit resolution"
            );
        }
        git(root, &["reset", "-q", "--hard"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-459 / PWR-483: diffs of a stopped merge
// ---------------------------------------------------------------------------

/// A stopped merge with text, CRLF, binary and missing-newline conflicts.
fn stopped_merge(root: &Path) -> Result {
    let write = |side: &str| -> Result {
        fs::write(root.join("text"), format!("a\nB-{side}\nc\nd\n"))?;
        fs::write(root.join("crlf"), format!("x\r\nY-{side}\r\nz\r\n"))?;
        fs::write(root.join("noeol"), format!("line {side}"))?;
        fs::write(root.join("bin"), format!("\0bin {side}\u{1}"))?;
        fs::write(root.join("ws"), format!("{side} \nkeep\n"))?;
        Ok(())
    };
    write("base")?;
    fs::write(root.join("clean"), "unchanged\n")?;
    commit_all(root, "base")?;
    git(root, &["checkout", "-q", "-b", "topic"])?;
    write("topic")?;
    commit_all(root, "topic")?;
    git(root, &["checkout", "-q", "main"])?;
    write("main")?;
    commit_all(root, "main")?;
    let merged = git_command(root).args(["merge", "topic"]).output()?;
    assert_eq!(merged.status.code(), Some(1), "{}", text(&merged));
    Ok(())
}

/// Finding W25B-2: `diff` (and `diff --cc`, `-c`, `--word-diff`) failed
/// with "unsupported capability: binary combined diff" as soon as a stopped
/// merge had a binary conflict. Git prints the combined header, the index
/// line and "Binary files differ" for that path.
///
/// Finding W25B-6: combined hunks marked unterminated lines with
/// "\ No newline at end of file", which Git's combined format never prints.
#[test]
fn combined_diff_of_a_stopped_merge_reports_binary_conflicts() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        stopped_merge(root)?;
        let label = format!("{hash}/{refs}");
        for args in [
            &["diff"][..],
            &["diff", "--cc"],
            &["diff", "-c"],
            &["diff", "--", "bin"],
            &["diff", "--", "text", "noeol"],
        ] {
            same_output(root, args, &label)?;
        }
        // A resolution without a final newline.
        fs::write(root.join("noeol"), "resolved")?;
        same_output(root, &["diff", "--", "noeol"], &label)?;
    }
    Ok(())
}

/// Finding W25B-3: `diff --check` and `diff HEAD --check` exited 0 with no
/// output for a stopped merge, so a pre-commit check passed a file full of
/// conflict markers. Git checks an unmerged path's "ours" stage (or the
/// tree) against the worktree file and exits 2.
#[test]
fn diff_check_reports_conflict_markers_in_unmerged_paths() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        stopped_merge(root)?;
        let label = format!("{hash}/{refs}");
        for args in [
            &["diff", "--check"][..],
            &["diff", "HEAD", "--check"],
            &["diff", "--check", "--", "text"],
            &["diff", "--cached", "--check"],
        ] {
            same_output(root, args, &label)?;
        }
        let check = rgit(root, &["diff", "--check"])?;
        assert_eq!(check.status.code(), Some(2), "{label}: {}", text(&check));
    }
    Ok(())
}

/// Finding W25B-4: `diff <tree>` and `diff --cached` refused a stopped merge
/// with "unsupported capability: combined conflict patches". Against a tree,
/// Git compares an unmerged path's worktree file like any other; against the
/// index it names the path as "* Unmerged path".
#[test]
fn diff_against_tree_or_index_handles_unmerged_paths() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        stopped_merge(root)?;
        fs::remove_file(root.join("ws"))?;
        let label = format!("{hash}/{refs}");
        for args in [
            &["diff", "HEAD"][..],
            &["diff", "HEAD", "--stat"],
            &["diff", "HEAD", "--numstat"],
            &["diff", "HEAD", "--name-status"],
            &["diff", "HEAD~1", "--", "text"],
            &["diff", "--cached"],
            &["diff", "--cached", "--name-status"],
            &["diff", "--cached", "HEAD~1", "--", "noeol", "text"],
        ] {
            same_output(root, args, &label)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-509 / PWR-482: push refspecs
// ---------------------------------------------------------------------------

/// A bare remote whose `dev` diverged from a clone's `dev`, and whose `main`
/// the clone fast-forwards.
fn push_fixture(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let source = root.join("source");
    fs::create_dir(&source)?;
    if !init(&source, hash, refs)? {
        return Ok(false);
    }
    for i in 1..=2 {
        fs::write(source.join("f"), format!("{i}\n"))?;
        commit_all(&source, &format!("c{i}"))?;
    }
    git(&source, &["branch", "dev"])?;
    git(&source, &["branch", "other"])?;
    let mut clone = vec!["clone", "-q", "--bare"];
    if refs == "reftable" {
        clone.push("--ref-format=reftable");
    }
    git(root, &[&clone[..], &["source", "bare"]].concat())?;
    let bare = root.join("bare");
    let tree = rev(&bare, "HEAD^{tree}")?;
    let diverged = String::from_utf8(
        git(
            &bare,
            &["commit-tree", "-m", "diverged", "-p", "HEAD~1", &tree],
        )?
        .stdout,
    )?;
    git(&bare, &["update-ref", "refs/heads/dev", diverged.trim()])?;
    let mut clone = vec!["clone", "-q"];
    if refs == "reftable" {
        clone.push("--ref-format=reftable");
    }
    git(root, &[&clone[..], &["bare", "work"]].concat())?;
    let work = root.join("work");
    git(&work, &["config", "maintenance.auto", "false"])?;
    git(&work, &["config", "gc.auto", "0"])?;
    git(&work, &["branch", "-f", "dev", "origin/main"])?;
    git(&work, &["branch", "-f", "other", "origin/main~1"])?;
    fs::write(work.join("x"), "x\n")?;
    commit_all(&work, "x")?;
    Ok(true)
}

fn copy_dir(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// A copy of the push fixture whose `origin` names the copied remote.
fn push_copy(template: &Path) -> Result<tempfile::TempDir> {
    let copy = tempfile::tempdir()?;
    copy_dir(template, copy.path())?;
    let bare = copy.path().join("bare");
    let url = bare.to_str().ok_or("fixture path")?;
    git(
        &copy.path().join("work"),
        &["config", "remote.origin.url", url],
    )?;
    Ok(copy)
}

fn refs_of(root: &Path) -> Result<String> {
    Ok(String::from_utf8(git(root, &["for-each-ref"])?.stdout)?)
}

/// Finding W25B-5: `push origin +dev` (and `+src:dst`) failed with "missing
/// reference +dev". A leading `+` forces that destination alone; an atomic
/// push with a forced and a fast-forward ref updates both, and other
/// non-fast-forward refspecs stay rejected.
#[test]
fn push_plus_refspec_forces_only_its_destination() -> Result {
    for (hash, refs) in MATRIX {
        let template = tempfile::tempdir()?;
        if !push_fixture(template.path(), hash, refs)? {
            continue;
        }
        for args in [
            &["origin", "+dev"][..],
            &["origin", "+refs/heads/dev:refs/heads/dev"],
            // A forced spec beside a rejected non-fast-forward one.
            &["origin", "+main:dev", "other"],
            &[
                "--atomic",
                "origin",
                "+dev",
                "main:other",
                "dev:refs/tags/t9",
            ],
        ] {
            let (oracle, ours) = (push_copy(template.path())?, push_copy(template.path())?);
            let expected = git_command(&oracle.path().join("work"))
                .arg("push")
                .args(args)
                .output()?;
            let actual = rgit(&ours.path().join("work"), &[&["push"][..], args].concat())?;
            let label = format!("{hash}/{refs} push {args:?}");
            assert_eq!(
                actual.status.code().map(|code| code != 0),
                expected.status.code().map(|code| code != 0),
                "{label}\nrgit: {}\ngit: {}",
                text(&actual),
                text(&expected)
            );
            assert_eq!(
                refs_of(&ours.path().join("bare"))?,
                refs_of(&oracle.path().join("bare"))?,
                "{label}: {}",
                text(&actual)
            );
            git(&ours.path().join("bare"), &["fsck", "--no-progress"])?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Audit coverage that found no defect: kept as seam regressions
// ---------------------------------------------------------------------------

/// PWR-489/PWR-497/PWR-488: a C Git split index with an untracked cache is
/// read through rgit's slab index view with pathspec magic, then rewritten by
/// rgit and read back by C Git.
#[test]
fn split_index_untr_and_pathspec_magic_round_trip_with_c_git() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        git(root, &["config", "core.untrackedCache", "true"])?;
        for dir in ["src/sub", "docs", "Lib"] {
            fs::create_dir_all(root.join(dir))?;
        }
        for path in ["src/a.c", "src/sub/b.c", "docs/R.md", "Lib/Up.C", "top.c"] {
            fs::write(root.join(path), format!("{path}\nTODO\n"))?;
        }
        fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
        commit_all(root, "base")?;
        git(
            root,
            &["update-index", "--split-index", "--untracked-cache"],
        )?;
        fs::write(root.join("src/a.c"), "changed\n")?;
        git(root, &["add", "src/a.c"])?;
        fs::write(root.join("docs/R.md"), "dirty\n")?;
        fs::write(root.join("src/new.c"), "untracked\n")?;
        git(root, &["status", "--porcelain"])?;
        let label = format!("{hash}/{refs}");
        for spec in [
            ":(exclude)src",
            ":(glob)**/*.c",
            ":(icase)lib",
            ":(attr:diff=cpp)",
            ":(top)docs",
        ] {
            same_output(root, &["status", "--short", "--", spec], &label)?;
            same_output(root, &["ls-files", "-s", "--", spec], &label)?;
            same_output(root, &["diff", "--name-only", "HEAD", "--", spec], &label)?;
        }
        same_output(root, &["status", "--porcelain=v2"], &label)?;
        let added = rgit(root, &["add", "--", ":(glob)**/*.c"])?;
        assert!(added.status.success(), "{label}: {}", text(&added));
        let index = fs::read(root.join(".git/index"))?;
        assert!(index.windows(4).any(|tag| tag == b"link"), "{label}");
        same_output(root, &["status", "--porcelain=v2"], &label)?;
        same_output(root, &["ls-files", "-s"], &label)?;
        git(root, &["fsck", "--no-progress"])?;
    }
    Ok(())
}
