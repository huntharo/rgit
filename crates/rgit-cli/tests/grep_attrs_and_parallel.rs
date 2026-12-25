//! PWR-827. Black-box Git oracles for binary selection and ordered delivery.
use crate::support::{Result, git, git_command, rgit};
use rgit_core::{
    Repository,
    grep::{Binary, Query, Source, with_worktree_stats},
};
use std::{fmt::Write as _, fs, io::Write as _, path::Path, process::Stdio};

fn compare(root: &Path, args: &[&str], oracle: &[&str]) -> Result {
    let expected = git(root, oracle)?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert!(
        actual.stdout == expected.stdout,
        "{args:?} first difference at byte {:?}, lengths {} vs {}",
        actual
            .stdout
            .iter()
            .zip(&expected.stdout)
            .position(|(a, b)| a != b),
        actual.stdout.len(),
        expected.stdout.len()
    );
    Ok(())
}

#[test]
fn diff_attributes_across_grep_sources() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        fs::create_dir(root.join("nested"))?;
        fs::write(
            root.join(".gitattributes"),
            b"forced -diff\nmacro binary\ntext diff\nnested/* -diff\n",
        )?;
        fs::write(
            root.join("nested/.gitattributes"),
            b"reset* !diff\ntext diff\ninfo diff\n",
        )?;
        fs::write(
            root.join(".git/info/attributes"),
            b"nested/info -diff\nforced_info diff\n",
        )?;
        for path in [
            "forced",
            "macro",
            "plain",
            "nested/info",
            "nested/inherit",
            "nested/reset",
        ] {
            fs::write(root.join(path), b"needle one\nneedle two\n")?;
        }
        for path in [
            "text",
            "forced_info",
            "default_nul",
            "nested/reset_nul",
            "nested/text",
        ] {
            fs::write(root.join(path), b"needle\0one\nneedle two\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "attributes"])?;
        let tree = git(root, &["rev-parse", "HEAD^{tree}"])?;
        let tree = std::str::from_utf8(&tree.stdout)?.trim();
        for source in ["", "--cached", "HEAD", tree] {
            for mode in ["", "-a", "--text", "-I", "-c"] {
                let mut args = vec!["grep", "-F"];
                if source == "--cached" {
                    args.push(source);
                }
                if !mode.is_empty() {
                    args.push(mode);
                }
                args.push("needle");
                if !source.starts_with("--") && !source.is_empty() {
                    args.push(source);
                }
                compare(root, &args, &args)?;
            }
        }
        // A worktree override wins even for cached and commit content. With
        // the file removed only worktree and cached walks fall back to the index.
        for missing in [false, true] {
            if missing {
                fs::remove_file(root.join(".gitattributes"))?;
            } else {
                fs::write(root.join(".gitattributes"), b"text -diff\nplain binary\n")?;
            }
            for args in [
                &["grep", "-F", "needle"][..],
                &["grep", "--cached", "-F", "needle"],
                &["grep", "-F", "needle", "HEAD"],
            ] {
                compare(root, args, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn binary_files_modes_follow_option_order() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), b"one binary\n")?;
    for name in ["one", "two"] {
        fs::write(root.join(name), b"needle\n")?;
    }
    git(root, &["add", "."])?;
    for (flags, oracle) in [
        (["-a", "--binary-files=binary"], &["grep", "needle"][..]),
        (["-I", "--binary-files=text"], &["grep", "-a", "needle"]),
        (["--binary-files=text", "-I"], &["grep", "-I", "needle"]),
        (
            ["-a", "--binary-files=without-match"],
            &["grep", "-I", "needle"],
        ),
        (
            ["--binary-files=without-match", "--text"],
            &["grep", "-a", "needle"],
        ),
    ] {
        compare(root, &["grep", flags[0], flags[1], "needle"], oracle)?;
    }
    Ok(())
}

#[test]
fn parallel_high_match_order_matches_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), b"*7 -diff\n*8 diff\n")?;
    for i in 0..160 {
        let line = if i % 10 == 8 { "hit\0\n" } else { "hit\n" };
        fs::write(root.join(format!("file{i:03}")), line.repeat(4096))?;
    }
    git(root, &["add", "."])?;
    let args = ["grep", "--threads=4", "-n", "-F", "hit"];
    let (result, stats) = with_worktree_stats(|| compare(root, &args, &args));
    result?;
    assert_eq!(stats.file_opens, 161);
    assert!(stats.worker_flushes > 0, "{stats:?}");
    assert_eq!(stats.worker_paths, stats.file_opens);
    Ok(())
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % limit as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

/// Patterns which never match an empty string. Git also selects the empty
/// line after a final newline for those, which docs/compatibility.md records.
fn pattern(random: &mut SplitMix64, kind: &str) -> String {
    const TERMS: &[&str] = &["a", "b", "x1", "_", "ab", "[ab]", "[^a]", "[a-c]", "."];
    let mut out = String::from(random.pick(&["", "", "", "^"]));
    match kind {
        "-F" => {
            return random
                .pick(&["a", "ab", "bca", "x1", " ", "_", "Ab"])
                .into();
        }
        "-G" => {
            for _ in 0..=random.below(3) {
                out += random.pick(TERMS);
                out += random.pick(&["", "a*", "b*c"]);
            }
        }
        _ => {
            for _ in 0..=random.below(3) {
                let (one, two) = (random.pick(TERMS), random.pick(TERMS));
                out += &match random.below(5) {
                    0 => format!("({one}|{two})"),
                    1 => format!("({one}{two})+"),
                    2 => format!("{one}{two}?"),
                    3 => format!("({one}){{1,3}}"),
                    _ => one.into(),
                };
            }
        }
    }
    out + random.pick(&["", "", "", "$"])
}

#[test]
fn random_searches_match_git_across_sources() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS").map_or(Ok(4), |n| n.parse())?;
    for seed in 0..runs {
        let mut random = SplitMix64(seed);
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let hash = ["sha1", "sha256"][random.below(2)];
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        for revision in 0..2 {
            // Enough files for several lanes, and one of several windows.
            for i in 0..90 {
                let parent = root.join(random.pick(&["", "s", "s/t", "u"]));
                fs::create_dir_all(&parent)?;
                let mut text = String::new();
                let lines = if i == 0 { 9000 } else { random.below(20) };
                for _ in 0..lines {
                    for _ in 0..random.below(12) {
                        text += random.pick(&["a", "b", "c", "A", "B", "x1", "_", " "]);
                    }
                    text += "\n";
                }
                if random.below(5) == 0 {
                    text.pop();
                }
                // Git for Windows never reports an empty last line.
                while cfg!(windows) && (text == "\n" || text.ends_with("\n\n")) {
                    text.pop();
                }
                if random.below(12) == 0 {
                    text = text.replace('\n', "\r\n");
                }
                fs::write(parent.join(format!("f{i}")), text)?;
            }
            if revision == 0 {
                git(root, &["add", "."])?;
                git(root, &["commit", "-qm", "files"])?;
            }
        }
        for query in 0..30 {
            let kind = random.pick(&["-F", "-G", "-E", "-E"]);
            let mut args = vec!["grep".to_owned(), kind.into()];
            for _ in 0..=random.below(6) / 5 {
                args.extend(["-e".into(), pattern(&mut random, kind)]);
            }
            for (flag, share) in [("-i", 3), ("-w", 3), ("-v", 7), ("-I", 9)] {
                // Git leaves the extent of a regex match to the platform
                // library, and macOS can miss a longest match with `{1,3}`.
                let portable = flag != "-w" || kind == "-F" || !cfg!(target_os = "macos");
                if random.below(share) == 0 && portable {
                    args.push(flag.into());
                }
            }
            args.push(
                random
                    .pick(&["-n", "-a", "-c", "-l", "-L", "-A1", "-B2", "-C3"])
                    .into(),
            );
            match random.below(3) {
                0 => args.push("--cached".into()),
                1 => args.push("HEAD".into()),
                _ => {}
            }
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let expected = git_command(root).args(&args).output()?;
            let actual = rgit(root, &args)?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "seed {seed} query {query} {args:?}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            let mut lines = actual
                .stdout
                .split(|&b| b == b'\n')
                .zip(expected.stdout.split(|&b| b == b'\n'));
            assert!(
                actual.stdout == expected.stdout,
                "seed {seed} query {query} {args:?}: {:?}",
                lines
                    .find(|(ours, theirs)| ours != theirs)
                    .map(|(ours, theirs)| (
                        String::from_utf8_lossy(ours),
                        String::from_utf8_lossy(theirs)
                    ))
            );
        }
    }
    Ok(())
}

#[test]
fn parallel_object_searches_match_git_in_order_and_cancel() -> Result {
    // One worker per 1,024 paths, after the caller reads the first 256.
    const PATHS: usize = 2_400;
    const WARM: usize = 256;
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let mut stream = String::from(
            "commit refs/heads/main\ncommitter T <t@example.invalid> 1700000000 +0000\ndata 1\nx\n",
        );
        let mut paths = Vec::new();
        for i in 0..PATHS {
            let path = format!("d{:02}/f{i:04}", i / 70);
            let mut text = format!("needle {i}\nother\nsome needle{i} again");
            if i % 3 == 0 {
                text += "\n";
            }
            if i % 401 == 0 {
                text += "\0";
            }
            writeln!(
                stream,
                "M 100644 inline {path}\ndata {}\n{text}",
                text.len()
            )?;
            paths.push(path.into_bytes());
        }
        let mut child = git_command(root)
            .args(["fast-import", "--quiet", "--done"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("fast-import stdin")?;
        input.write_all(stream.as_bytes())?;
        input.write_all(b"done\n")?;
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["repack", "-adq"])?;
        git(root, &["read-tree", "main"])?;

        for source in ["--cached", "main"] {
            for search in [
                &["-n", "needle"][..],
                &["-w", "-c", "needle"],
                &["-E", "needle[0-9]*[05]$"],
                // `-i` alone would make the test helper spawn a process.
                &["-l", "--ignore-case", "NEEDLE 7"],
                &["-F", "absent"],
            ] {
                let mut args = vec!["grep", "--threads=4"];
                args.extend(search);
                // Git takes options only before the pattern.
                let at = if source == "--cached" { 1 } else { args.len() };
                args.insert(at, source);
                let expected = git_command(root).args(&args).output()?;
                let (actual, stats) = with_worktree_stats(|| rgit(root, &args));
                let actual = actual?;
                assert_eq!(stats.worker_paths, PATHS - WARM, "{hash} {args:?}");
                assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
                assert!(actual.stdout == expected.stdout, "{hash} {args:?}");
                assert!(actual.stderr.is_empty(), "{actual:?}");
            }
        }

        // Stop within the workers' part, with every lane still producing.
        let repo = Repository::discover(root)?;
        let patterns = [b"needle".to_vec()];
        for (source, revisions) in [
            (Source::Index, vec![]),
            (Source::Worktree, vec![b"main".to_vec()]),
        ] {
            let query = Query {
                binary: Binary::Text,
                threads: 4,
                recurse_submodules: false,
                patterns: &patterns,
                fixed: true,
                extended: false,
                ignore_case: false,
                invert: false,
                word: false,
                without_match: false,
                summary: false,
                before: 0,
                after: 0,
                paths: &[],
                revisions: &revisions,
            };
            let mut seen = Vec::new();
            let (stopped, stats) = with_worktree_stats(|| {
                repo.grep(&query, source, |matched| {
                    seen.push(matched.path);
                    if seen.len() == WARM + 400 {
                        return Err(rgit_core::Error::UnsupportedCapability("visitor stopped"));
                    }
                    Ok(())
                })
            });
            assert!(matches!(
                stopped,
                Err(rgit_core::Error::UnsupportedCapability("visitor stopped"))
            ));
            assert_eq!(seen, paths[..WARM + 400]);
            assert!(stats.worker_paths >= 400, "{stats:?}");
            assert!(stats.worker_paths < PATHS - WARM, "{stats:?}");
        }
    }
    Ok(())
}
