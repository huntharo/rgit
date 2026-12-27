//! C Git oracles on both checked-out trees and standalone, index-free bare clones.
use crate::support::{Result, git, git_command, rgit, same};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
        ],
    )?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", subject])?;
    Ok(())
}

fn clone_bare(root: &Path) -> Result<tempfile::TempDir> {
    let bare = tempfile::tempdir()?;
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            ".",
            bare.path().to_str().ok_or("path")?,
        ],
    )?;
    assert!(!bare.path().join("index").exists());
    Ok(bare)
}

#[test]
fn language_drivers_use_the_selected_source_in_bare_and_worktree_diffs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1")?;
    fs::write(
        root.join(".gitattributes"),
        "*.[ch] diff=cpp\n*.rs diff=rust\n*.dts[io] diff=dts\n",
    )?;
    for name in ["pci_walk_bus", "pci_walk_bus_locked"] {
        for (file, heading) in [
            ("one.c", "int handle(void)\n{\nretry:"),
            ("two.h", "int other(void)\n{\nout_drop:"),
            (
                "module.rs",
                "pub(crate) fn module() {\n    mod __module_init {{",
            ),
            ("clocks.dtsi", "/ {\n\tcamcc: clock-controller@ade0000 {"),
        ] {
            fs::write(
                root.join(file),
                format!("{heading}\n\t// a\n\t// b\n\t// c\n\t// d\n\t{name}(bus, arg);\n}}\n"),
            )?;
        }
        commit(root, name)?;
    }
    let bare = clone_bare(root)?;
    let args = ["diff", "--word-diff=plain", "HEAD^..HEAD"];
    let expected = git(root, &args)?.stdout;
    let patch = std::str::from_utf8(&expected)?;
    for snippet in [
        "[-pci_walk_bus-]{+pci_walk_bus_locked+}(bus,",
        "@@ int handle(void)",
        "@@ int other(void)",
        "@@ mod __module_init {{",
        "@@ camcc: clock-controller@ade0000 {",
    ] {
        assert!(patch.contains(snippet), "{patch}");
    }
    for dir in [root, bare.path()] {
        same(dir, &args)?;
        same(dir, &["diff", "HEAD^", "HEAD"])?;
        for source in [&["--attr-source=HEAD"][..], &["-c", "attr.tree=HEAD"]] {
            let selected = [source, &args].concat();
            same(dir, &selected)?;
            assert_eq!(rgit(dir, &selected)?.stdout, expected);
        }
    }
    Ok(())
}

#[test]
fn blame_width_depends_on_visible_markers_and_object_format() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash)?;
        for text in ["original", "changed"] {
            fs::write(root.join("file"), format!("root\n{text}\n"))?;
            commit(root, text)?;
        }
        let bare = clone_bare(root)?;
        for dir in [root, bare.path()] {
            for range in ["2,2", "1,2"] {
                for options in [
                    &["blame"][..],
                    &["-c", "core.abbrev=9", "blame"],
                    &["-c", "core.abbrev=9", "blame", "--abbrev=6"],
                    &["blame", "--abbrev=0"],
                    &["blame", "-l"],
                    &["blame", "-b"],
                    &["blame", "--root"],
                ] {
                    same(
                        dir,
                        &[options, &["-L", range, "HEAD", "--", "file"]].concat(),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn compare(expected: &Path, actual: &Path, args: &[&str]) -> Result {
    let reference = git_command(expected).args(args).output()?;
    let output = rgit(actual, args)?;
    assert_eq!(
        output.status.code(),
        reference.status.code(),
        "{args:?} {output:?}"
    );
    assert_eq!(output.stdout, reference.stdout, "{args:?}");
    assert_eq!(output.stderr, reference.stderr, "{args:?}");
    Ok(())
}

#[test]
fn quiet_mutations_preserve_results_and_requested_output() -> Result {
    for quiet in ["-q", "--quiet"] {
        let reference = tempfile::tempdir()?;
        let actual = tempfile::tempdir()?;
        let (a, b) = (reference.path(), actual.path());
        for root in [a, b] {
            init(root, "sha1")?;
            fs::write(root.join("file"), "base\n")?;
            commit(root, "base")?;
            git(root, &["branch", "old"])?;
            fs::write(root.join("second"), "next\n")?;
            commit(root, "second")?;
            fs::write(root.join("file"), "dirty\n")?;
        }
        for args in [
            &["checkout", quiet][..],
            &["checkout", quiet, "old"],
            &["branch", quiet],
            &["branch", quiet, "--show-current"],
            &["branch", quiet, "--track", "topic", "main"],
            &["branch", quiet, "-D", "topic"],
            &["stash", "push", quiet, "-m", "saved"],
            &["stash", "push", quiet],
            &["merge", quiet, "--ff-only", "--progress", "main"],
            &["merge", quiet, "main"],
            &["merge", quiet],
            &["branch", quiet, "--set-upstream-to=main", "old"],
            &["merge", quiet],
            &["checkout", quiet, "-b", "created"],
            &["branch", quiet, "--show-current"],
            &["checkout", quiet, "--orphan", "unborn"],
            &["checkout", quiet, "created"],
        ] {
            compare(a, b, args)?;
        }
        for args in [
            &["rev-parse", "HEAD", "old", "created", "stash^{tree}"][..],
            &["status", "--porcelain"],
            &["branch", "--list"],
        ] {
            assert_eq!(git(a, args)?.stdout, git(b, args)?.stdout, "{args:?}");
        }
    }
    Ok(())
}

#[test]
fn bare_quiet_branch_keeps_listing_and_errors() -> Result {
    let tmp = tempfile::tempdir()?;
    init(tmp.path(), "sha1")?;
    fs::write(tmp.path().join("file"), "base")?;
    commit(tmp.path(), "base")?;
    let a = clone_bare(tmp.path())?;
    let b = clone_bare(tmp.path())?;
    for args in [
        &["branch", "-q", "topic"][..],
        &["branch", "--quiet"],
        &["branch", "-q", "-d", "topic"],
        &["merge", "-q", "main"],
        &["checkout", "-q"],
        &["stash", "push", "--quiet"],
    ] {
        compare(a.path(), b.path(), args)?;
    }
    // The existing deletion diagnostic spells out the full ref. Quiet
    // must keep it, with Git's nonzero status and no standard output.
    let args = ["branch", "--quiet", "-d", "missing"];
    let reference = git_command(a.path()).args(args).output()?;
    let output = rgit(b.path(), &args)?;
    assert_eq!(output.status.code(), reference.status.code());
    assert_eq!(output.stdout, reference.stdout);
    assert!(!output.stderr.is_empty());
    assert_eq!(
        output.stderr,
        rgit(b.path(), &["branch", "-d", "missing"])?.stderr
    );
    Ok(())
}

#[test]
fn filter_selects_history_and_classified_pairs_before_rendering() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash)?;
        for file in ["deleted", "modified", "original"] {
            fs::write(root.join(file), format!("old {file}\n"))?;
        }
        commit(root, "root")?;
        fs::write(root.join("modified"), "middle\n")?;
        commit(root, "earlier")?;
        fs::rename(root.join("original"), root.join("renamed"))?;
        fs::remove_file(root.join("deleted"))?;
        fs::write(root.join("added"), "brand new\n")?;
        fs::write(root.join("modified"), "after\n")?;
        commit(root, "mixed")?;
        fs::write(root.join("later"), "not modified\n")?;
        commit(root, "newest")?;
        let bare = clone_bare(root)?;
        for dir in [root, bare.path()] {
            for value in ["M", "R", "AM", "d", "D*", "T", "ar", "*", "Aa"] {
                let filter = format!("--diff-filter={value}");
                for args in [
                    &["log", "--format=%s"][..],
                    &["log", "-M", "--name-status", "--format=%s"],
                    &["show", "--format=%s", "HEAD^"],
                    &["show", "--name-status", "--format=%s", "HEAD^"],
                    &["diff-tree", "-r", "-M", "HEAD^"],
                    &["diff-tree", "-r", "-M", "--name-status", "HEAD^^", "HEAD^"],
                ] {
                    same(dir, &[args, &[filter.as_str()]].concat())?;
                }
            }
            for args in [
                &["log", "--diff-filter=M", "--format=%s", "-n1"][..],
                &["log", "--reverse", "--diff-filter=M", "--format=%s", "-n1"],
                &[
                    "log",
                    "--diff-filter=M",
                    "--skip=1",
                    "--format=%s",
                    "--",
                    "modified",
                ],
                &["log", "--diff-filter=M", "--format=%s", "-p"],
                &[
                    "log",
                    "--diff-filter=d",
                    "--format=%s",
                    "--follow",
                    "-p",
                    "--",
                    "renamed",
                ],
                &["log", "--diff-filter=A", "--diff-filter=M", "--format=%s"],
                &["log", "--diff-filter=R", "--stat", "--format=%s"],
                &["show", "--diff-filter=M", "--format=%s", "HEAD"],
                &["show", "--diff-filter=A", "--stat", "--format=%s", "HEAD^"],
                &["show", "--diff-filter=d", "--raw", "--format=%s", "HEAD^"],
                &["show", "--diff-filter=R", "-s", "HEAD"],
                &["diff-tree", "-r", "-M", "--diff-filter=R", "-p", "HEAD^"],
                &[
                    "diff-tree",
                    "-r",
                    "-M",
                    "--diff-filter=M",
                    "--exit-code",
                    "HEAD",
                ],
                &[
                    "diff-tree",
                    "-r",
                    "-M",
                    "--diff-filter=R",
                    "--quiet",
                    "HEAD^",
                ],
                &[
                    "diff-tree",
                    "-r",
                    "-M",
                    "--diff-filter=d",
                    "--name-only",
                    "-z",
                    "HEAD^",
                ],
                &[
                    "diff-tree",
                    "-r",
                    "-M",
                    "--diff-filter=R",
                    "--format=%s",
                    "HEAD^",
                ],
            ] {
                same(dir, args)?;
            }
            for cmd in ["log", "show", "diff-tree"] {
                compare(dir, dir, &[cmd, "--diff-filter=AZ", "HEAD"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn combined_filter_keeps_merge_header_and_intersects_parents() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1")?;
    fs::write(root.join("file"), "base\n")?;
    commit(root, "base")?;
    git(root, &["branch", "side"])?;
    fs::write(root.join("file"), "main\n")?;
    commit(root, "main")?;
    git(root, &["checkout", "-q", "side"])?;
    fs::write(root.join("file"), "side\n")?;
    commit(root, "side")?;
    let conflict = git_command(root).args(["merge", "main"]).output()?;
    assert_eq!(conflict.status.code(), Some(1));
    fs::write(root.join("file"), "resolution\n")?;
    commit(root, "merged")?;
    let bare = clone_bare(root)?;
    for dir in [root, bare.path()] {
        for filter in ["--diff-filter=M", "--diff-filter=A", "--diff-filter=d"] {
            same(dir, &["show", filter, "--format=%s"])?;
            same(dir, &["show", filter, "--name-status", "--format=%s"])?;
            same(
                dir,
                &["diff-tree", "-r", "--cc", filter, "--name-status", "HEAD"],
            )?;
        }
    }
    Ok(())
}
