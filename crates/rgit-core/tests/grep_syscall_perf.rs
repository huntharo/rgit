//! Deterministic worktree I/O counters and C Git parity for `grep` (PWR-758).

use std::{fs, path::Path};

use rgit_core::{
    Repository,
    grep::{Binary, Matches, Query, Source, no_index, with_worktree_stats},
};

use crate::common::{Result, git, git_command};

fn base_query<'a>(patterns: &'a [Vec<u8>]) -> Query<'a> {
    Query {
        binary: Binary::Report,
        threads: 1,
        recurse_submodules: false,
        patterns,
        fixed: false,
        extended: false,
        ignore_case: false,
        invert: false,
        word: false,
        without_match: false,
        summary: false,
        before: 0,
        after: 0,
        paths: &[],
        revisions: &[],
    }
}

fn format_lines(matches: &[Matches], line_numbers: bool, context: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut printed = false;
    for entry in matches {
        let name = if entry.revision.is_empty() {
            entry.path.clone()
        } else {
            [entry.revision.as_slice(), b":", &entry.path].concat()
        };
        if entry.binary {
            out.extend_from_slice(b"Binary file ");
            out.extend_from_slice(&name);
            out.extend_from_slice(b" matches\n");
            printed = true;
            continue;
        }
        if printed && context {
            out.extend_from_slice(b"--\n");
        }
        let mut last: Option<usize> = None;
        for line in &entry.lines {
            if context && last.is_some_and(|prev| prev + 1 < line.number) {
                out.extend_from_slice(b"--\n");
            }
            last = Some(line.number);
            let sep = if line.selected { b":" } else { b"-" };
            out.extend_from_slice(&name);
            out.extend_from_slice(sep);
            if line_numbers {
                out.extend_from_slice(line.number.to_string().as_bytes());
                out.extend_from_slice(sep);
            }
            out.extend_from_slice(&line.bytes);
            out.push(b'\n');
        }
        printed = true;
    }
    out
}

fn git_grep_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git_command(root).arg("grep").args(args).output()?;
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "git grep {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn init_grid_repo(
    dirs: usize,
    files_per_dir: usize,
    hit_every: usize,
) -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let mut seq = 0usize;
    for d in 0..dirs {
        let dir = root.join(format!("dir_{d:02}"));
        fs::create_dir_all(&dir)?;
        for f in 0..files_per_dir {
            let body = if hit_every != 0 && seq.is_multiple_of(hit_every) {
                format!("alpha line\nneedle_hit_{seq:04} payload\nomega line\n")
            } else {
                format!("alpha line {seq:04}\nmiddle filler content\nomega line\n")
            };
            fs::write(dir.join(format!("file_{f:04}.txt")), body)?;
            seq += 1;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "grid"])?;
    Ok(tmp)
}

#[test]
fn grep_dir_opens_scale_with_directories_not_files() -> Result {
    let patterns = vec![b"needle_hit".to_vec()];
    let dirs = 12usize;

    let small_tmp = init_grid_repo(dirs, 10, 17)?;
    let small_repo = Repository::discover(small_tmp.path())?;
    let mut small_matches = Vec::new();
    let (found, small_stats) = with_worktree_stats(|| {
        small_repo.grep(&base_query(&patterns), Source::Worktree, |m| {
            small_matches.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(small_stats.dir_opens, dirs);
    assert_eq!(small_stats.file_opens, dirs * 10);
    assert_eq!(small_stats.pre_open_lstats, 0);
    assert_eq!(small_stats.cold_lstats, 0);

    // 4x files per directory across the same D directories: serial dir_opens
    // remains O(D) == D, and parallel dir_opens stays bounded at O(D).
    let large_tmp = init_grid_repo(dirs, 40, 17)?;
    let large_repo = Repository::discover(large_tmp.path())?;
    let mut serial_matches = Vec::new();
    let (found, serial_stats) = with_worktree_stats(|| {
        large_repo.grep(&base_query(&patterns), Source::Worktree, |m| {
            serial_matches.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(serial_stats.dir_opens, dirs);
    assert_eq!(serial_stats.file_opens, dirs * 40);
    assert_eq!(serial_stats.pre_open_lstats, 0);
    assert_eq!(serial_stats.cold_lstats, 0);

    let mut parallel_query = base_query(&patterns);
    parallel_query.threads = 4;
    let mut parallel_matches = Vec::new();
    let (found, parallel_stats) = with_worktree_stats(|| {
        large_repo.grep(&parallel_query, Source::Worktree, |m| {
            parallel_matches.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert!(
        parallel_stats.dir_opens <= dirs + 3,
        "expected O(D) dir opens in parallel, got {} for {dirs} dirs",
        parallel_stats.dir_opens
    );
    assert_eq!(parallel_stats.file_opens, dirs * 40);
    assert_eq!(parallel_stats.pre_open_lstats, 0);
    assert_eq!(
        format_lines(&serial_matches, true, false),
        format_lines(&parallel_matches, true, false)
    );

    // Nested hierarchy: shared ancestors `a` and `a/b` are opened once, not per leaf.
    let nested_tmp = tempfile::tempdir()?;
    let nested_root = nested_tmp.path();
    git(nested_root, &["init", "-qb", "main"])?;
    for branch in 0..6 {
        let dir = nested_root.join(format!("a/b/c{branch}"));
        fs::create_dir_all(&dir)?;
        for i in 0..20 {
            fs::write(dir.join(format!("f{i:02}.txt")), b"content without match\n")?;
        }
    }
    git(nested_root, &["add", "."])?;
    git(nested_root, &["commit", "-qm", "nested"])?;
    let nested_repo = Repository::discover(nested_root)?;
    let (found, nested_stats) = with_worktree_stats(|| {
        nested_repo.grep(&base_query(&patterns), Source::Worktree, |_| Ok(()))
    });
    assert!(!found?);
    // `a` (1) + `a/b` (1) + 6 leaf dirs = 8 dir opens for 120 files.
    assert_eq!(nested_stats.dir_opens, 8);
    assert_eq!(nested_stats.file_opens, 120);
    assert_eq!(nested_stats.pre_open_lstats, 0);
    Ok(())
}

#[test]
fn grep_skips_pre_open_lstat_and_handles_special_entries() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("secret.txt"), b"needle_hit outside\n")?;

    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("sub"))?;
    fs::create_dir_all(root.join("gone_dir"))?;
    fs::write(root.join("top.txt"), b"needle_hit top\n")?;
    fs::write(root.join("sub/keep.txt"), b"needle_hit keep\n")?;
    fs::write(root.join("sub/missing.txt"), b"needle_hit missing\n")?;
    fs::write(root.join("sub/became_dir.txt"), b"needle_hit dir\n")?;
    fs::write(root.join("gone_dir/item.txt"), b"needle_hit gone\n")?;
    #[cfg(unix)]
    fs::write(root.join("sub/became_link.txt"), b"needle_hit orig\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;

    // Mutate worktree: delete file, delete whole dir, replace file with dir,
    // and (on Unix) replace file with symlink pointing outside the worktree.
    fs::remove_file(root.join("sub/missing.txt"))?;
    fs::remove_dir_all(root.join("gone_dir"))?;
    fs::remove_file(root.join("sub/became_dir.txt"))?;
    fs::create_dir(root.join("sub/became_dir.txt"))?;
    #[cfg(unix)]
    {
        fs::remove_file(root.join("sub/became_link.txt"))?;
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.join("sub/became_link.txt"),
        )?;
    }

    let patterns = vec![b"needle_hit".to_vec()];
    let repo = Repository::discover(root)?;
    let mut matches = Vec::new();
    let (found, stats) = with_worktree_stats(|| {
        repo.grep(&base_query(&patterns), Source::Worktree, |m| {
            matches.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(stats.pre_open_lstats, 0);
    #[cfg(unix)]
    assert_eq!(
        stats.cold_lstats, 1,
        "only the symlink leaf should take the cold lstat path"
    );
    #[cfg(not(unix))]
    assert_eq!(stats.cold_lstats, 0);

    let paths: Vec<Vec<u8>> = matches.iter().map(|m| m.path.clone()).collect();
    assert_eq!(paths, vec![b"sub/keep.txt".to_vec(), b"top.txt".to_vec()]);
    assert_eq!(
        format_lines(&matches, true, false),
        git_grep_stdout(root, &["-n", "needle_hit"])?
    );
    Ok(())
}

#[test]
fn grep_reuses_buffer_and_completes_single_read_per_file() -> Result {
    // Part 1: heterogeneous sizes (0 bytes, 50 bytes, 500 bytes, 4 KiB, 32 KiB)
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let sizes = [0usize, 50, 500, 4096, 32768];
    let mut total_files = 0usize;
    for d in 0..6 {
        let dir = root.join(format!("d{d:02}"));
        fs::create_dir_all(&dir)?;
        for (i, &size) in sizes.iter().enumerate() {
            for copy in 0..2 {
                let mut data = vec![b'a'; size];
                if size >= 16 && copy == 1 {
                    data[..10].copy_from_slice(b"needle_hit");
                }
                fs::write(dir.join(format!("f_{i}_{copy}.txt")), &data)?;
                total_files += 1;
            }
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "sizes"])?;

    let patterns = vec![b"needle_hit".to_vec()];
    let repo = Repository::discover(root)?;
    let mut hits = 0usize;
    let (found, stats) = with_worktree_stats(|| {
        repo.grep(&base_query(&patterns), Source::Worktree, |_| {
            hits += 1;
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(hits, 6 * 4);
    assert_eq!(stats.file_opens, total_files);
    assert_eq!(stats.read_calls, total_files);
    assert_eq!(stats.pre_open_lstats, 0);
    assert!(
        stats.buffer_allocs <= 6,
        "expected reusable buffer to allocate O(1) times across {total_files} files, got {}",
        stats.buffer_allocs
    );

    // Part 2: 300 uniform 512-byte files -> exactly 1 buffer allocation and 1 read/file.
    let uniform_tmp = tempfile::tempdir()?;
    let uniform_root = uniform_tmp.path();
    git(uniform_root, &["init", "-qb", "main"])?;
    let body = vec![b'z'; 512];
    for d in 0..10 {
        let dir = uniform_root.join(format!("u{d:02}"));
        fs::create_dir_all(&dir)?;
        for f in 0..30 {
            fs::write(dir.join(format!("f{f:03}.txt")), &body)?;
        }
    }
    git(uniform_root, &["add", "."])?;
    git(uniform_root, &["commit", "-qm", "uniform"])?;
    let uniform_repo = Repository::discover(uniform_root)?;
    let (found, ustats) = with_worktree_stats(|| {
        uniform_repo.grep(&base_query(&patterns), Source::Worktree, |_| Ok(()))
    });
    assert!(!found?);
    assert_eq!(ustats.dir_opens, 10);
    assert_eq!(ustats.file_opens, 300);
    assert_eq!(ustats.read_calls, 300);
    assert_eq!(ustats.buffer_allocs, 1);
    assert_eq!(ustats.pre_open_lstats, 0);
    Ok(())
}

#[test]
fn grep_literal_prefilter_skips_non_matching_files_with_exact_parity() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    for d in 0..10 {
        let dir = root.join(format!("p{d:02}"));
        fs::create_dir_all(&dir)?;
        for f in 0..10 {
            let name = dir.join(format!("f{f:02}.txt"));
            let content: Vec<u8> = match (d, f) {
                (1, 2) => b"before\nneedle_hit once\nafter1\nafter2\n".to_vec(),
                (4, 5) => b"xneedle_hit partial\nline2\nneedle_hit whole\nno_newline".to_vec(),
                (7, 8) => b"NEEDLE_HIT upper\r\nplain\r\n".to_vec(),
                (8, 1) => {
                    let mut bin = b"bin\0needle_hit\n".to_vec();
                    bin.extend_from_slice(b"tail\n");
                    bin
                }
                _ => format!("plain dir {d} file {f}\nsecond line\n").into_bytes(),
            };
            fs::write(name, content)?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "prefilter"])?;

    let repo = Repository::discover(root)?;
    let patterns = vec![b"needle_hit".to_vec()];

    // Case-sensitive literal query skips all 97 non-matching files in the prefilter
    // (3 files contain exact `needle_hit`: (1,2), (4,5), and binary (8,1)).
    let mut matches = Vec::new();
    let (found, stats) = with_worktree_stats(|| {
        repo.grep(&base_query(&patterns), Source::Worktree, |m| {
            matches.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(stats.prefilter_skips, 97);
    assert_eq!(
        format_lines(&matches, true, false),
        git_grep_stdout(root, &["-n", "needle_hit"])?
    );

    let mut literal = base_query(&patterns);
    literal.fixed = true;
    literal.threads = 4;
    let mut direct = Vec::new();
    let (found, stats) = with_worktree_stats(|| {
        repo.grep(&literal, Source::Worktree, |m| {
            direct.push(m);
            Ok(())
        })
    });
    assert!(found?);
    assert_eq!(stats.direct_lines, 3);
    assert_eq!(stats.file_opens, 100);
    assert_eq!(
        format_lines(&direct, true, false),
        git_grep_stdout(root, &["-F", "-n", "needle_hit"])?
    );

    // Check parity across -w, -i, -v, -c, -l, -L, -I, -a, -B/-A, multiple -e, -E.
    type QueryCase = (&'static [&'static str], fn(&mut Query<'_>));
    let cases: &[QueryCase] = &[
        (&["-n", "-w", "needle_hit"], |q| q.word = true),
        (&["-n", "-i", "needle_hit"], |q| q.ignore_case = true),
        (&["-n", "-I", "needle_hit"], |q| q.binary = Binary::Skip),
        (&["-n", "-a", "needle_hit"], |q| q.binary = Binary::Text),
        (&["-n", "-B", "1", "-A", "2", "-I", "needle_hit"], |q| {
            q.before = 1;
            q.after = 2;
            q.binary = Binary::Skip;
        }),
        (&["-n", "-v", "-I", "needle_hit"], |q| {
            q.invert = true;
            q.binary = Binary::Skip;
        }),
    ];
    for &(git_args, configure) in cases {
        let mut q = base_query(&patterns);
        configure(&mut q);
        let mut got = Vec::new();
        repo.grep(&q, Source::Worktree, |m| {
            got.push(m);
            Ok(())
        })?;
        let context = q.before != 0 || q.after != 0;
        assert_eq!(
            format_lines(&got, true, context),
            git_grep_stdout(root, git_args)?,
            "mismatch for {git_args:?}"
        );
    }

    // -c, -l, -L parity
    {
        let mut q = base_query(&patterns);
        q.summary = true;
        let mut got_c = Vec::new();
        let mut got_l = Vec::new();
        repo.grep(&q, Source::Worktree, |m| {
            got_c.extend_from_slice(&m.path);
            got_c.extend_from_slice(format!(":{}\n", m.count).as_bytes());
            got_l.extend_from_slice(&m.path);
            got_l.push(b'\n');
            Ok(())
        })?;
        assert_eq!(got_c, git_grep_stdout(root, &["-c", "needle_hit"])?);
        assert_eq!(got_l, git_grep_stdout(root, &["-l", "needle_hit"])?);
    }
    {
        let mut q = base_query(&patterns);
        q.summary = true;
        q.without_match = true;
        let mut got = Vec::new();
        let (_, lstats) = with_worktree_stats(|| {
            repo.grep(&q, Source::Worktree, |m| {
                got.extend_from_slice(&m.path);
                got.push(b'\n');
                Ok(())
            })
        });
        assert_eq!(lstats.prefilter_skips, 97);
        assert_eq!(got, git_grep_stdout(root, &["-L", "needle_hit"])?);
    }

    // Multiple -e literal patterns + extended regex parity
    let multi = vec![b"needle_hit".to_vec(), b"NEEDLE_HIT".to_vec()];
    let mut multi_matches = Vec::new();
    let (_, mstats) = with_worktree_stats(|| {
        repo.grep(&base_query(&multi), Source::Worktree, |m| {
            multi_matches.push(m);
            Ok(())
        })
    });
    assert_eq!(mstats.prefilter_skips, 96);
    assert_eq!(
        format_lines(&multi_matches, true, false),
        git_grep_stdout(root, &["-n", "-e", "needle_hit", "-e", "NEEDLE_HIT"])?
    );

    let ext = vec![b"(needle|NEEDLE)_HIT".to_vec()];
    let mut ext_q = base_query(&ext);
    ext_q.extended = true;
    ext_q.ignore_case = true;
    let mut ext_matches = Vec::new();
    repo.grep(&ext_q, Source::Worktree, |m| {
        ext_matches.push(m);
        Ok(())
    })?;
    assert_eq!(
        format_lines(&ext_matches, true, false),
        git_grep_stdout(root, &["-n", "-E", "-i", "(needle|NEEDLE)_HIT"])?
    );
    Ok(())
}

#[test]
fn grep_matches_c_git_across_sources_threads_and_symlink_boundaries() -> Result {
    let tmp = init_grid_repo(10, 30, 19)?;
    let root = tmp.path();

    // Modify one tracked file only in worktree, add untracked + ignored files,
    // and delete one tracked file from worktree.
    fs::write(root.join(".gitignore"), b"ignored.txt\n")?;
    fs::write(
        root.join("dir_00/file_0001.txt"),
        b"worktree only needle_hit\n",
    )?;
    fs::write(root.join("untracked_hit.txt"), b"untracked needle_hit\n")?;
    fs::write(root.join("ignored.txt"), b"ignored needle_hit\n")?;
    fs::remove_file(root.join("dir_02/file_0000.txt"))?;

    // Add a child submodule.
    let sub_origin = tempfile::tempdir()?;
    git(sub_origin.path(), &["init", "-qb", "main"])?;
    fs::write(sub_origin.path().join("child.txt"), b"sub needle_hit\n")?;
    git(sub_origin.path(), &["add", "."])?;
    git(sub_origin.path(), &["commit", "-qm", "sub"])?;
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "-q",
            "add",
            &sub_origin.path().to_string_lossy(),
            "submod",
        ],
    )?;
    git(root, &["add", ".gitignore", ".gitmodules", "submod"])?;
    git(root, &["commit", "-qm", "with submodule"])?;
    // Re-apply worktree-only edit after commit so worktree != index != HEAD~1.
    fs::write(
        root.join("dir_00/file_0001.txt"),
        b"worktree edit needle_hit\n",
    )?;

    let repo = Repository::discover(root)?;
    let patterns = vec![b"needle_hit".to_vec()];

    // Worktree: serial vs parallel vs C Git
    for threads in [1usize, 4] {
        let mut q = base_query(&patterns);
        q.threads = threads;
        let mut matches = Vec::new();
        repo.grep(&q, Source::Worktree, |m| {
            matches.push(m);
            Ok(())
        })?;
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(root, &["-n", "needle_hit"])?,
            "worktree mismatch with threads={threads}"
        );
    }

    // --cached (Source::Index)
    {
        let mut matches = Vec::new();
        repo.grep(&base_query(&patterns), Source::Index, |m| {
            matches.push(m);
            Ok(())
        })?;
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(root, &["-n", "--cached", "needle_hit"])?
        );
    }

    // Tree-ish (HEAD)
    {
        let revs = vec![b"HEAD".to_vec()];
        let mut q = base_query(&patterns);
        q.revisions = &revs;
        let mut matches = Vec::new();
        repo.grep(&q, Source::Worktree, |m| {
            matches.push(m);
            Ok(())
        })?;
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(root, &["-n", "needle_hit", "HEAD"])?
        );
    }

    // --untracked (Source::Untracked)
    {
        let mut matches = Vec::new();
        repo.grep(&base_query(&patterns), Source::Untracked, |m| {
            matches.push(m);
            Ok(())
        })?;
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(root, &["-n", "--untracked", "needle_hit"])?
        );
    }

    // --recurse-submodules (serial & parallel)
    for threads in [1usize, 4] {
        let mut q = base_query(&patterns);
        q.threads = threads;
        q.recurse_submodules = true;
        let mut matches = Vec::new();
        repo.grep(&q, Source::Worktree, |m| {
            matches.push(m);
            Ok(())
        })?;
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(root, &["-n", "--recurse-submodules", "needle_hit"])?,
            "submodule mismatch with threads={threads}"
        );
    }

    // --no-index on a standalone directory
    {
        let plain = tempfile::tempdir()?;
        for d in 0..4 {
            let dir = plain.path().join(format!("n{d}"));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("a.txt"), format!("no_index needle_hit {d}\n"))?;
            fs::write(dir.join("b.txt"), "plain content\n")?;
        }
        let mut matches = Vec::new();
        let (found, stats) = with_worktree_stats(|| {
            no_index(plain.path(), &base_query(&patterns), |m| {
                matches.push(m);
                Ok(())
            })
        });
        assert!(found?);
        assert_eq!(stats.dir_opens, 4);
        assert_eq!(stats.pre_open_lstats, 0);
        assert_eq!(stats.read_calls, 8);
        assert_eq!(
            format_lines(&matches, true, false),
            git_grep_stdout(plain.path(), &["--no-index", "-n", "needle_hit"])?
        );
    }

    // ADR-0004 security boundary: symlinked ancestor directory must be rejected
    // and never leak content from outside the worktree.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir()?;
        fs::write(
            outside.path().join("file_0000.txt"),
            b"escaped needle_hit\n",
        )?;
        fs::remove_dir_all(root.join("dir_05"))?;
        std::os::unix::fs::symlink(outside.path(), root.join("dir_05"))?;

        for threads in [1usize, 4] {
            let mut q = base_query(&patterns);
            q.threads = threads;
            let mut leaked = Vec::new();
            let err = repo.grep(&q, Source::Worktree, |m| {
                leaked.push(m);
                Ok(())
            });
            assert!(
                err.is_err(),
                "symlinked ancestor must fail (threads={threads})"
            );
            assert!(
                !leaked.iter().any(|m| m.path.starts_with(b"dir_05/")),
                "must never read through symlinked ancestor"
            );
        }
    }

    Ok(())
}

#[test]
fn grep_workers_stream_past_retention_limit_and_cancel() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    // Thirty-two of these matches exceed 8 MiB. Every worker has to
    // deliver multiple messages even within its first path batch.
    let line = "needle".repeat(48 * 1024);
    let patterns = vec![b"needle".to_vec()];
    let mut query = base_query(&patterns);
    query.fixed = true;
    query.threads = 4;
    for n in [64, 128, 256] {
        for i in (if n == 64 { 0 } else { n / 2 })..n {
            fs::write(root.join(format!("f{i:03}")), &line)?;
        }
        git(root, &["add", "."])?;
        let repo = Repository::discover(root)?;
        let mut seen = 0;
        let (result, stats) = with_worktree_stats(|| {
            repo.grep(&query, Source::Worktree, |entry| {
                assert_eq!(entry.path, format!("f{seen:03}").as_bytes());
                assert_eq!(entry.lines[0].bytes.len(), line.len());
                seen += 1;
                Ok(())
            })
        });
        assert!(result?);
        assert_eq!(seen, n);
        assert_eq!(stats.file_opens, n);
        assert_eq!(stats.worker_paths, n);
        assert!(stats.worker_flushes >= n / 32, "{stats:?}");
        assert!(stats.buffer_allocs <= 4, "{stats:?}");
    }
    let repo = Repository::discover(root)?;
    let mut visits = 0;
    let stopped = repo.grep(&query, Source::Worktree, |_| {
        visits += 1;
        Err(rgit_core::Error::UnsupportedCapability("visitor stopped"))
    });
    assert!(matches!(
        stopped,
        Err(rgit_core::Error::UnsupportedCapability("visitor stopped"))
    ));
    assert_eq!(visits, 1);
    Ok(())
}

#[test]
fn literal_counters_exclude_regex_word_and_inverted_scans() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("hit"), "a needle b\nother\n")?;
    fs::write(root.join("miss"), "nothing\nhere\n")?;
    fs::write(root.join("part"), "needles\n")?;
    git(root, &["add", "."])?;
    let repo = Repository::discover(root)?;
    let measure = |pattern: &str, change: &dyn Fn(&mut Query<'_>)| -> Result<(usize, usize)> {
        let patterns = vec![pattern.as_bytes().to_vec()];
        let mut query = base_query(&patterns);
        change(&mut query);
        let (found, stats) =
            with_worktree_stats(|| repo.grep(&query, Source::Worktree, |_| Ok(())));
        found?;
        Ok((stats.prefilter_skips, stats.direct_lines))
    };
    assert_eq!(measure("needle", &|q| q.fixed = true)?, (1, 2));
    assert_eq!(measure("needle", &|q| q.ignore_case = true)?, (1, 2));
    // An occurrence within a longer word is not a rejected buffer.
    assert_eq!(measure("needle", &|q| q.word = true)?, (1, 1));
    assert_eq!(measure("needle", &|q| q.invert = true)?, (0, 0));
    assert_eq!(measure("needle", &|q| q.after = 1)?, (1, 0));
    assert_eq!(measure("^a.*b$", &|_| ())?, (0, 0));
    assert_eq!(measure("^absent.*b$", &|_| ())?, (0, 0));
    Ok(())
}
