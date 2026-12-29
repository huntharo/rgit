//! Black-box history pattern and exhaustive rename limit comparisons.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).env("LC_ALL", "C").output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    assert_eq!(
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr),
        "{args:?}"
    );
    Ok(())
}

#[test]
fn history_patterns_choose_the_last_engine_before_pagination() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        for message in [
            "fix the parser",
            "Revert a patch",
            "(fix|revert)",
            "unrelated",
            "fix 123",
        ] {
            git(root, &["commit", "--allow-empty", "-m", message])?;
        }
        for cmd in ["log", "rev-list", "show"] {
            for flags in [
                &["-E"][..],
                &["--extended-regexp", "--regexp-ignore-case"],
                &["-E", "-F"],
                &["--fixed-strings", "-E", "-i"],
                &["-P", "-E", "-F", "-E"],
                &["--perl-regexp", "-F"],
                &["-E", "--basic-regexp"],
                &["-E", "-P", "--basic-regexp", "-i"],
            ] {
                let mut args = vec![cmd];
                args.extend_from_slice(flags);
                args.extend(["--grep=(fix|revert)", "-n", "3"]);
                if cmd != "rev-list" {
                    args.extend(["-s", "--format=%s"]);
                }
                args.push("HEAD");
                compare(root, &args)?;
            }
            compare(root, &[cmd, "-E", "-P", "--grep=fix", "HEAD"])?;
            // PCRE is optional in C Git. Check its exact refusal where available.
            let perl = [cmd, "-E", "-P", "--grep=(fix|revert)", "HEAD"];
            if !git_command(root).args(perl).output()?.status.success() {
                compare(root, &perl)?;
            }
        }
        // Distribution of seven binary choices fits the bound exactly.
        let at_limit = format!("--grep={}", "(a|b)".repeat(7));
        compare(root, &["log", "-E", &at_limit, "--format=%s"])?;
        let oversized = format!("{at_limit}(a|b)");
        for unsupported in [
            &["log", "-E", &oversized][..],
            &["log", "-E", "--grep=(fix|revert)+"],
            &[
                "log",
                "-E",
                "--all-match",
                "--grep=(fix|revert)",
                "--grep=123",
            ],
        ] {
            let out = rgit(root, unsupported)?;
            assert_eq!(out.status.code(), Some(128), "{unsupported:?}");
            assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
        }
        compare(root, &["log", "-E", "--grep=^fix( 123)?$", "--format=%s"])?;
        for args in [
            &[
                "show",
                "-s",
                "-E",
                "--grep=^(fix|revert) [0-9]+$",
                "--format=%s",
                "HEAD",
                "HEAD~",
            ][..],
            &["show", "-s", "-E", "--grep=^revert", "--format=%s", "HEAD"],
            &["log", "-E", "--grep=(fix|revert)", "-n", "100", "--oneline"],
            &["log", "-E", "--grep=.*(^fix|XYZnever)", "--format=%s"],
            &["log", "-E", "--grep=(3$|XYZnever).*", "--format=%s"],
            &["log", "-E", "--grep=^fix [0-9]{2,4}$", "--format=%s"],
            &[
                "rev-list",
                "-E",
                "--grep=^(fix|revert) [[:digit:]]{3}$",
                "HEAD",
            ],
            &[
                "log",
                "-E",
                "--grep=^(fix|revert)",
                "-i",
                "--skip=1",
                "-n",
                "1",
                "--format=%s",
            ],
            &[
                "rev-list",
                "-E",
                "--author=^(Test|Other)",
                "--grep=(fix|revert)",
                "HEAD",
            ],
        ] {
            compare(root, args)?;
        }
    }
    Ok(())
}

fn rename_fixture(hash: &str, destinations: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    fs::create_dir(root.join("before"))?;
    fs::write(root.join("before/exact"), "identical\n")?;
    fs::write(
        root.join("before/source"),
        "shared data for inexact matching\nold\n",
    )?;
    fs::write(
        root.join("before/same"),
        "a unique basename also gets an early match\nold\n",
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "before"])?;
    git(root, &["rm", "-qr", "before"])?;
    fs::create_dir(root.join("after"))?;
    fs::write(root.join("after/moved"), "identical\n")?;
    fs::write(
        root.join("after/target"),
        "shared data for inexact matching\nnew\n",
    )?;
    fs::write(
        root.join("after/same"),
        "a unique basename also gets an early match\nnew\n",
    )?;
    for i in 1..destinations {
        fs::write(
            root.join(format!("after/other-{i}")),
            format!("unrelated {i}\n"),
        )?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "after"])?;
    Ok(dir)
}

#[test]
fn limit_uses_residual_matrix_and_warns_only_when_exhaustive_search_is_skipped() -> Result {
    for hash in ["sha1", "sha256"] {
        for destinations in [4, 5] {
            let dir = rename_fixture(hash, destinations)?;
            let root = dir.path();
            let oracle = git(root, &["diff", "-l2", "--name-status", "HEAD~", "HEAD"])?;
            let names = String::from_utf8(oracle.stdout)?;
            assert!(names.contains("R100\tbefore/exact\tafter/moved"));
            assert!(names.contains("before/same\tafter/same"));
            assert_eq!(
                names.contains("before/source\tafter/target"),
                destinations == 4
            );
            assert_eq!(oracle.stderr.is_empty(), destinations == 4);
            for cmd in ["diff", "log", "show"] {
                for options in [
                    &[][..],
                    &["-l2"],
                    &["-l0"],
                    &["-l", "1"],
                    &["-l-1"],
                    &["-l1", "-l3"],
                ] {
                    let mut args = vec!["-c", "diff.renameLimit=1", cmd, "--name-status"];
                    args.extend_from_slice(options);
                    match cmd {
                        "diff" => args.extend(["HEAD~", "HEAD"]),
                        "log" => args.extend(["--format=%s", "-n", "1"]),
                        _ => args.extend(["--format=%s", "HEAD"]),
                    }
                    compare(root, &args)?;
                }
            }
            git(root, &["config", "diff.renameLimit", "2"])?;
            for options in [
                &["diff", "--diff-algorithm=histogram", "HEAD~", "HEAD"][..],
                &["diff", "--quiet", "-M", "-l1", "HEAD~", "HEAD"],
                &[
                    "diff-tree",
                    "-r",
                    "-M",
                    "-l1",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &["show", "--grep=neverXYZ", "-M", "-l1", "HEAD"],
                &["show", "--format=%s", "-m", "--name-status", "-M", "-l1"],
                &["show", "--format=%s", "--raw", "-M", "-l1"],
                &["log", "-1", "--format=%s", "--stat", "-M", "-l1"],
                &["log", "-1", "--format=%s", "--stat", "-M", "-l0"],
                &["diff", "-M100%", "--name-status", "HEAD~", "HEAD"],
                &["diff", "--no-renames", "--name-status", "HEAD~", "HEAD"],
                &["diff", "-C", "-l1", "--name-status", "HEAD~", "HEAD"],
                &[
                    "-c",
                    "diff.renameLimit=0",
                    "diff",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &[
                    "-c",
                    "diff.renameLimit=0",
                    "diff",
                    "-l1",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &[
                    "-c",
                    "merge.renameLimit=0",
                    "diff",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &["show", "-l1", "--format=%s", "HEAD"],
                &["show", "-l1", "--name-status", "--diff-filter=M", "HEAD"],
                &["show", "-l1", "-C", "--name-status", "HEAD"],
                &["log", "-l1", "--name-status", "--diff-filter=M", "-1"],
                &["log", "-l1", "--format=%s", "-p", "-n", "1"],
            ] {
                compare(root, options)?;
            }
        }
    }
    Ok(())
}

#[test]
fn renamed_history_stats_use_diff_line_counts_and_raw_abbreviations() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "core.abbrev", "11"])?;
        for (name, bytes) in [("old", "a\rb\rc"), ("new", "x\ry\rz")] {
            if name == "new" {
                git(root, &["rm", "old"])?;
            }
            fs::write(
                root.join(name),
                format!("a long line shared by both files\n{bytes}\n"),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", name])?;
        }
        compare(root, &["log", "-1", "--format=%s", "--stat", "-M", "-l0"])?;
        compare(root, &["show", "--format=%s", "--raw", "-M", "-l0"])?;
    }
    Ok(())
}

#[test]
fn show_maps_identities_before_reading_diff_inputs() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = rename_fixture(hash, 5)?;
        let root = dir.path();
        git(
            root,
            &[
                "commit",
                "--amend",
                "--no-edit",
                "--author=Alias <alias@example.org>",
            ],
        )?;
        fs::write(
            root.join(".mailmap"),
            "Canonical <person@example.org> Alias <alias@example.org>\n",
        )?;
        for flag in ["--mailmap", "--no-mailmap"] {
            for author in ["--author=Canonical", "--author=Alias"] {
                for end in ["HEAD", "HEAD~..HEAD"] {
                    compare(root, &["show", "-s", "--format=%an %s", flag, author, end])?;
                }
            }
        }
        let oid = String::from_utf8(git(root, &["rev-parse", "HEAD:after/target"])?.stdout)?;
        let oid = oid.trim();
        fs::remove_file(root.join(".git/objects").join(&oid[..2]).join(&oid[2..]))?;
        compare(root, &["show", "--grep=neverXYZ", "-M", "-l0", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn harder_retries_changed_sources_and_preserves_exact_copies() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        for i in 0..12 {
            fs::write(root.join(format!("unchanged-{i}")), format!("kept {i}\n"))?;
        }
        fs::write(root.join("gone"), "distinctive shared content\nold\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "old"])?;
        git(root, &["rm", "gone"])?;
        fs::write(root.join("moved"), "distinctive shared content\nnew\n")?;
        fs::write(root.join("extra"), "unrelated\n")?;
        fs::copy(root.join("unchanged-1"), root.join("duplicate"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "new"])?;
        for limit in ["-l1", "-l2", "-l0"] {
            compare(
                root,
                &[
                    "diff",
                    "-C",
                    "--find-copies-harder",
                    limit,
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
            )?;
        }
    }
    Ok(())
}

#[test]
fn combined_matches_and_direct_history_use_the_effective_limit() -> Result {
    use rgit_core::{
        BStr, Repository,
        log_show::{Decorate, HistoryDiff, HistoryOptions},
    };
    for hash in ["sha1", "sha256"] {
        let dir = rename_fixture(hash, 5)?;
        let root = dir.path();
        let other =
            String::from_utf8(git(root, &["commit-tree", "HEAD~^{tree}", "-m", "other"])?.stdout)?;
        let merge = String::from_utf8(
            git(
                root,
                &[
                    "commit-tree",
                    "HEAD^{tree}",
                    "-p",
                    "HEAD~",
                    "-p",
                    other.trim(),
                    "-m",
                    "combined",
                ],
            )?
            .stdout,
        )?;
        git(root, &["config", "diff.renameLimit", "1"])?;
        for limit in ["-l1", "-l0"] {
            compare(
                root,
                &["show", "--cc", "--format=%s", "-M", limit, merge.trim()],
            )?;
            for cmd in ["show", "log"] {
                compare(
                    root,
                    &[
                        cmd,
                        "-1",
                        "--stat",
                        "--cc",
                        "--format=%s",
                        "-M",
                        limit,
                        merge.trim(),
                    ],
                )?;
            }
            compare(
                root,
                &[
                    "show",
                    "--stat",
                    "--cc",
                    "--format=%s",
                    "-M",
                    limit,
                    merge.trim(),
                ],
            )?;
        }
        let repo = Repository::discover_history(root)?;
        for maximum in [None, Some(1), Some(0)] {
            let mut options = HistoryOptions {
                walk: Default::default(),
                filters: Default::default(),
                paths: &[],
                diff: HistoryDiff::NameStatus,
                similarity: Default::default(),
                graph: false,
                show_pulls: false,
                pickaxe: None,
                find_object: None,
                show_trees: false,
                pickaxe_regex: false,
                pickaxe_lines: None,
                line_trace: None,
                pickaxe_all: false,
                follow: false,
                decorate: Decorate::No,
                abbreviation: None,
            };
            options.walk.max_count = Some(1);
            options.similarity.rename_limit = maximum;
            let input = rgit_core::diff_plumbing::TreeDiffOptions {
                recursive: true,
                renames: Some(50),
                similarity: options.similarity,
                ..Default::default()
            };
            let (_, warning) = options.similarity.with_rename_warnings(|| {
                repo.combined_rows_with_options(
                    BStr::new(merge.trim()),
                    &[BStr::new(b"HEAD~"), BStr::new(other.trim())],
                    &input,
                )
            })?;
            assert_eq!(
                warning.combined_needed,
                if maximum == Some(0) { 0 } else { 5 }
            );
            assert_eq!(warning.needed, 0);
            let tips = [BStr::new(b"HEAD")];
            for rows in [
                repo.history_filtered(&tips, &options)?,
                repo.history_filtered_with_mailmap(&tips, &options, None)?,
            ] {
                assert_eq!(
                    rows[0]
                        .files
                        .iter()
                        .any(|f| f.path == b"after/target" && f.status == b'R'),
                    maximum == Some(0)
                );
            }
        }
    }
    Ok(())
}

/// Read-only reproduction of the two upstream performance matrix commands.
/// The most recent merge may be tiny, so exercise a known oversize range too.
#[test]
#[ignore = "set RGIT_LINUX_REPO to a local Linux clone with v6.12 and v6.15"]
fn linux_history_and_histogram() -> Result {
    let path = std::env::var_os("RGIT_LINUX_REPO").ok_or("missing RGIT_LINUX_REPO")?;
    let root = Path::new(&path);
    for args in [
        &["log", "-E", "--grep=(fix|revert)", "-n", "100", "--oneline"][..],
        &["diff", "--diff-algorithm=histogram", "HEAD^1", "HEAD^2"],
        &["diff", "--diff-algorithm=histogram", "v6.12", "v6.15"],
    ] {
        let expected = git_command(root)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .args(args)
            .output()?;
        let actual = crate::support::rgit_subprocess(root, args)?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{args:?}"
        );
        assert!(
            !expected.stdout.is_empty() && expected.stdout == actual.stdout,
            "{args:?}"
        );
        assert_eq!(expected.stderr, actual.stderr, "{args:?}");
    }
    Ok(())
}
