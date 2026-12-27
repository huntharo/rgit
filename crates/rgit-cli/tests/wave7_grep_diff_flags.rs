//! PWR-1073. Independent fixtures compared with the installed Git.
use crate::support::{Result, git, same};
use std::fs;

fn repository(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", &format!("--object-format={hash}")],
    )?;
    Ok(dir)
}

#[test]
fn function_headers_context_and_separators() -> Result {
    let dir = repository("sha1")?;
    let root = dir.path();
    let text = b"// lead\n\n// doc\none() {\n  a\n  hit1\n  b\n\n  hit2\n}\n\n// doc\ntwo() {\n  a\n  hit3\n}\n \t\n\nthree() {\n  hit4\n}\n\n";
    fs::write(root.join("a"), text)?;
    fs::write(root.join("b"), &text[..text.len() - 2])?;
    git(root, &["add", "."])?;
    for args in [
        &["grep", "-pn", "hit"][..],
        &["grep", "--show-function", "-n", "-C1", "hit"],
        &["grep", "-p", "-A5", "-B3", "hit"],
        &["grep", "-p", "-n", "two()"],
        &["grep", "-p", "--heading", "--break", "hit"],
        &["grep", "-W", "hit"],
        &[
            "grep",
            "--function-context",
            "-n",
            "-e",
            "hit1",
            "-e",
            "hit4",
        ],
        &["grep", "-Wp", "-n", "two()"],
        &["grep", "-W", "-A3", "-B4", "--column", "hit"],
        &["grep", "-W", "-n", "--heading", "--break", "hit"],
        &["grep", "-W", "-c", "hit"],
        &["grep", "-W", "-o", "-n", "hit"],
        &["grep", "-W", "-o", "-C2", "hit"],
        &["grep", "-W", "-n", "lead"],
        &["grep", "-W", "-n", "absent"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

#[test]
fn grep_uses_configured_and_builtin_headings_across_sources() -> Result {
    let dir = repository("sha256")?;
    let root = dir.path();
    fs::write(
        root.join(".gitattributes"),
        "*.py diff=python\n*.rs diff=rust\n*.c diff=cpp\n*.custom diff=wave\n",
    )?;
    fs::write(
        root.join("a.py"),
        "class A:\n    def run(self):\n        hit()\n\n    def stop(self):\n        pass\n",
    )?;
    fs::write(
        root.join("a.rs"),
        "impl A {\n    fn run() {\n        hit();\n    }\n}\n",
    )?;
    fs::write(
        root.join("a.c"),
        "// doc\nint run(void)\n{\n  hit();\n}\n\nint other(void);\n",
    )?;
    fs::write(
        root.join("a.custom"),
        "% section\n% skip\ntext\nhit\n\n% next\n",
    )?;
    git(root, &["config", "diff.wave.xfuncname", "!^% skip\n^%"])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "drivers"])?;
    for args in [
        &["grep", "-p", "-n", "hit"][..],
        &["grep", "-W", "--cached", "hit"],
        &["grep", "-W", "-p", "hit", "HEAD"],
        &["grep", "-p", "hit", "HEAD^{tree}"],
        &[
            "-c",
            "diff.wave.xfuncname=^text",
            "grep",
            "-p",
            "hit",
            "--",
            "a.custom",
        ],
    ] {
        same(root, args)?;
    }
    fs::remove_file(root.join(".gitattributes"))?;
    same(root, &["grep", "-p", "--cached", "hit"])?;
    fs::write(root.join(".gitattributes"), "")?;
    same(root, &["grep", "-W", "hit", "HEAD"])?;
    same(root, &["--attr-source=HEAD", "grep", "-W", "hit"])?;
    Ok(())
}

#[test]
fn compact_stat_lifecycle_modes_renames_binary_and_widths() -> Result {
    // Stage modes directly so the same fixture works without filesystem
    // symlinks or executable-bit support.
    for hash in ["sha1", "sha256"] {
        let dir = repository(hash)?;
        let root = dir.path();
        fs::create_dir(root.join("dir"))?;
        for path in [
            "gone",
            "old-exe",
            "old-link",
            "to-link",
            "from-link",
            "dir/rename",
            "chmod",
        ] {
            fs::write(root.join(path), path)?;
        }
        git(root, &["add", "."])?;
        let mode = |path: &str, mode: &str| -> Result {
            let id = String::from_utf8(git(root, &["rev-parse", &format!(":{path}")])?.stdout)?;
            git(
                root,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("{mode},{},{path}", id.trim()),
                ],
            )?;
            Ok(())
        };
        mode("old-exe", "100755")?;
        mode("old-link", "120000")?;
        mode("from-link", "120000")?;
        git(root, &["commit", "-qm", "before"])?;
        for path in ["gone", "old-link"] {
            git(root, &["update-index", "--force-remove", path])?;
        }
        fs::rename(root.join("dir/rename"), root.join("dir/renamed"))?;
        git(root, &["update-index", "--force-remove", "dir/rename"])?;
        fs::write(root.join("new"), "new\n")?;
        fs::write(root.join("new-exe"), "exe\n")?;
        fs::write(root.join("new-link"), "link")?;
        fs::write(root.join("new-bin"), b"\0data")?;
        fs::write(root.join("empty"), "")?;
        git(
            root,
            &[
                "add",
                "dir/renamed",
                "new",
                "new-exe",
                "new-link",
                "new-bin",
                "empty",
            ],
        )?;
        for path in ["dir/renamed", "new-exe", "chmod"] {
            mode(path, "100755")?;
        }
        mode("new-link", "120000")?;
        mode("old-exe", "100644")?;
        mode("from-link", "100644")?;
        mode("to-link", "120000")?;
        same(root, &["diff", "--compact-summary", "--cached"])?;
        git(root, &["commit", "-qm", "after"])?;
        git(root, &["repack", "-ad"])?;
        for options in [
            &[][..],
            &["-R"],
            &["--stat=24,10"],
            &["--stat-count=3"],
            &["--stat-width=30", "--stat-graph-width=4"],
            &["--numstat"],
            &["-z", "--numstat"],
            &["--shortstat"],
            &["--color=always"],
            &["--summary"],
        ] {
            let mut args = vec!["diff", "--compact-summary"];
            args.extend_from_slice(options);
            args.push("HEAD^..HEAD");
            same(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn color_words_order_regex_and_driver_override() -> Result {
    let dir = repository("sha1")?;
    let root = dir.path();
    fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
    fs::write(
        root.join("test.c"),
        "int test(void)\n{\n  x=compute(val, 123);\n  a++;\n}\n",
    )?;
    fs::write(
        root.join("words"),
        "context\nred, old 42.\nsecond line!\n\nend",
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial"])?;
    fs::write(
        root.join("test.c"),
        "int test(void)\n{\n  x=compute(var, 456);\n  a--;\n}\n",
    )?;
    fs::write(
        root.join("words"),
        "context\nred: new 24.\nsecond change!\n\nend",
    )?;
    fs::write(root.join("binary"), b"\0new")?;
    git(root, &["add", "."])?;
    same(
        root,
        &["diff", "--cached", "--color-words=.", "--color=never"],
    )?;
    git(root, &["commit", "-qm", "changes"])?;
    for options in [
        &["--color-words"][..],
        &["--color=always", "--color-words"],
        &["--color=never", "--color-words"],
        &["--color-words", "--color=auto"],
        &["--color-words", "--no-color"],
        &["--color-words=."],
        &["--color-words=[a-z]+"],
        &["--color-words=[[:alnum:]_]+|[^[:space:]]"],
        &["--color-words=[^[:space:]]+"],
        &["--color-words=x*"],
        &["--color-words", "--word-diff=plain"],
        &["--word-diff=plain", "--color-words"],
        &["--word-diff=color", "--color=never"],
        &["-p", "--compact-summary", "--color-words"],
        &["--color-words=["],
        &["--color-words="],
    ] {
        let mut args = vec!["diff"];
        args.extend_from_slice(options);
        args.push("HEAD^..HEAD");
        same(root, &args)?;
    }
    Ok(())
}

#[test]
fn seeded_function_and_diff_oracle() -> Result {
    use crate::w50_read_hotspot_audit::{SplitMix64, runs};
    for hash in ["sha1", "sha256"] {
        let dir = repository(hash)?;
        let root = dir.path();
        for seed in 0..runs(3)? {
            eprintln!("seed={seed} hash={hash}");
            let mut rng = SplitMix64(0xb703 + seed);
            let lines = [
                "F", "G", "  hit", "  body", "", "// doc", " hit hit", "Xhit", "}",
            ];
            let mut text = String::from("Header\n  hit\n");
            for _ in 0..3 + rng.below(24) {
                text.push_str(lines[rng.below(lines.len())]);
                text.push('\n');
            }
            fs::write(root.join("file"), &text)?;
            git(root, &["add", "file"])?;
            for mode in ["-p", "-W", "-Wo"] {
                let context = format!("-C{}", rng.below(3));
                same(root, &["grep", mode, "-n", &context, "hit"])?;
            }
            let new = text.replace("hit", ["new", "blue sky", "new!"][rng.below(3)]);
            fs::write(root.join("file"), new)?;
            same(root, &["diff", "--compact-summary"])?;
            let color = ["--color-words", "--color-words=[a-z]+", "--color-words=."];
            same(root, &["diff", color[rng.below(color.len())]])?;
        }
    }
    Ok(())
}

#[test]
fn compact_and_word_diff_work_scales_with_changed_files() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    for count in [32, 64, 128] {
        let dir = repository("sha1")?;
        let root = dir.path();
        for i in 0..count {
            fs::write(
                root.join(format!("p{i:03}")),
                format!("entry {i} old value\n"),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "old"])?;
        for i in 0..count {
            fs::write(
                root.join(format!("p{i:03}")),
                format!("entry {i} new value\n"),
            )?;
        }
        git(root, &["add", "."])?;
        for option in ["--compact-summary", "--color-words=[a-z]+"] {
            reset_hotpath_counters();
            same(root, &["diff", "--cached", option])?;
            let work = hotpath_counters();
            eprintln!(
                "files={count} {option} rows={} transitions={}",
                work.compact_stat_rows, work.word_regex_transitions
            );
            if option == "--compact-summary" {
                assert_eq!(work.compact_stat_rows, count);
            } else {
                assert!(
                    (count..=300 * count).contains(&work.word_regex_transitions),
                    "{work:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn review_no_index_uses_repository_drivers_for_untracked_files() -> Result {
    let dir = repository("sha1")?;
    let root = dir.path();
    fs::create_dir(root.join("src"))?;
    fs::write(root.join(".gitattributes"), "src/*.py diff=python\n")?;
    fs::write(
        root.join("src/code.py"),
        "class Example:\n    def one(self):\n        hit()\n\n    def two(self):\n        pass\n",
    )?;
    for cwd in [root, &root.join("src")] {
        for arg in ["-pn", "-Wn"] {
            same(cwd, &["grep", "--no-index", arg, "hit"])?;
        }
    }
    Ok(())
}

#[test]
fn review_color_words_porcelain_runs_include_the_prefix() -> Result {
    let dir = repository("sha256")?;
    let root = dir.path();
    fs::write(root.join("a"), "old value\nremoved\ncontext\n")?;
    git(root, &["add", "a"])?;
    fs::write(root.join("a"), "new value\nadded\ncontext\n")?;
    same(root, &["diff", "--color-words", "--word-diff=porcelain"])?;
    same(
        root,
        &[
            "diff",
            "--color-words",
            "--word-diff=porcelain",
            "--no-color",
        ],
    )?;
    Ok(())
}
