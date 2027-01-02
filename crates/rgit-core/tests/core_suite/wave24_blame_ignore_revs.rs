//! Wave 24 Lane 4 (`PWR-1331` / `W24-D`) tests covering:
//! - Distilled regression fixtures for the `NixOS/nixpkgs` 7-byte
//!   `blame -w --ignore-revs-file` fuzzy line-remapping mismatch (certainty-driven
//!   DFS + bigram subtraction, whitespace normalization, original-hunk `±10`
//!   window, and Pass 2 whole-file `>= 10`-bigram rescue) across SHA-1 & SHA-256.
//! - Seeded model-based differential testing (MBT) comparing `rgit-core`
//!   `blame -w --ignore-revs-file` against black-box C Git across merges,
//!   chained ignored commits, whitespace rewrites, pure insertions, moves, and
//!   unblamable hunks.
//! - Deterministic `n`/`2n`/`4n` scaling tests for unindexed first-parent walks
//!   (no commit-graph) and ignored-commit hunk remapping.

use std::{collections::BTreeSet, fs, path::Path, process::Command};

use rgit_core::{
    BStr, ObjectId, Repository,
    blame::BlameOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::Result;

fn git_in(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join(".missing-global-config"))
        .env("GIT_AUTHOR_NAME", "Wave24 Test")
        .env("GIT_AUTHOR_EMAIL", "wave24@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wave24 Test")
        .env("GIT_COMMITTER_EMAIL", "wave24@example.invalid")
        .env("GIT_AUTHOR_DATE", "1767400000 +0000")
        .env("GIT_COMMITTER_DATE", "1767400000 +0000")
        .args(["-c", "gc.auto=0"])
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn init_repo(root: &Path, hash: &str) -> Result {
    git_in(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    Ok(())
}

fn head_oid(root: &Path) -> Result<String> {
    Ok(String::from_utf8(git_in(root, &["rev-parse", "HEAD"])?)?
        .trim()
        .to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PorcelainRow {
    oid: String,
    original: usize,
    path: String,
    ignored: bool,
    unblamable: bool,
}

fn parse_git_line_porcelain(raw: &[u8]) -> Vec<PorcelainRow> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    let mut oid = String::new();
    let mut original = 0usize;
    let mut path = String::new();
    let mut ignored = false;
    let mut unblamable = false;
    for line in text.lines() {
        if line.starts_with('\t') {
            out.push(PorcelainRow {
                oid: oid.clone(),
                original,
                path: path.clone(),
                ignored,
                unblamable,
            });
            ignored = false;
            unblamable = false;
        } else if let Some(rest) = line.strip_prefix("filename ") {
            path = rest.to_string();
        } else if line == "ignored" {
            ignored = true;
        } else if line == "unblamable" {
            unblamable = true;
        } else {
            let mut parts = line.split_whitespace();
            if let (Some(tok), Some(orig), Some(_final)) =
                (parts.next(), parts.next(), parts.next())
                && (tok.len() == 40 || tok.len() == 64)
                && tok.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(parsed_orig) = orig.parse::<usize>()
            {
                oid = tok.to_string();
                original = parsed_orig;
            }
        }
    }
    out
}

fn rgit_rows(
    repo: &Repository,
    path: &[u8],
    ignore_whitespace: bool,
    ignore_revs: &BTreeSet<String>,
) -> Result<Vec<PorcelainRow>> {
    let mut options = BlameOptions {
        ignore_whitespace,
        ..Default::default()
    };
    for rev in ignore_revs {
        options
            .ignore_revs
            .insert(ObjectId::from_hex(rev.as_bytes())?);
    }
    let blame = repo.blame_with_options(Some(BStr::new(b"HEAD")), path, &options)?;
    Ok(blame
        .lines
        .iter()
        .map(|line| {
            let origin = &blame.origins[line.origin];
            PorcelainRow {
                oid: origin.id.to_string(),
                original: line.original,
                path: String::from_utf8_lossy(&origin.path).into_owned(),
                ignored: line.ignored,
                unblamable: line.unblamable,
            }
        })
        .collect())
}

fn git_rows(
    root: &Path,
    path: &str,
    ignore_whitespace: bool,
    ignore_revs: &BTreeSet<String>,
) -> Result<Vec<PorcelainRow>> {
    let mut args = vec![
        "-c".to_string(),
        "blame.markIgnoredLines=true".to_string(),
        "-c".to_string(),
        "blame.markUnblamableLines=true".to_string(),
        "blame".to_string(),
        "--line-porcelain".to_string(),
        "--no-ignore-revs-file".to_string(),
    ];
    if ignore_whitespace {
        args.push("-w".to_string());
    }
    for rev in ignore_revs {
        args.push("--ignore-rev".to_string());
        args.push(rev.clone());
    }
    args.push("HEAD".to_string());
    args.push("--".to_string());
    args.push(path.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw = git_in(root, &refs)?;
    Ok(parse_git_line_porcelain(&raw))
}

#[test]
fn nixpkgs_fuzzy_ignore_revs_regression_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        // Commit 1: base Nix-style attribute set with similar prefixes,
        // distinct suffixes, and a distant block for Pass-2 whole-file rescue.
        let mut base = String::from("{\n");
        for i in 0..18 {
            base.push_str(&format!(
                "  pkg_{i:02} = callPackage ../by-name/pk/pkg_{i:02}/package.nix {{ }};\n"
            ));
        }
        base.push_str("  anchor_mid = callPackage ../tools/anchor-mid.nix { };\n");
        // Overlapping boilerplate lines where certainty DFS + bigram subtraction
        // disambiguates closely related variants.
        base.push_str(
            "  python3Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python3; });\n",
        );
        base.push_str(
            "  python311Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python311; });\n",
        );
        base.push_str(
            "  python312Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python312; });\n",
        );
        base.push_str(
            "  distant_helper = callPackage ../development/libraries/distant-helper-lib { inherit stdenv fetchFromGitHub; };\n",
        );
        base.push_str("}\n");
        fs::write(root.join("all-packages.nix"), &base)?;
        git_in(root, &["add", "all-packages.nix"])?;
        git_in(root, &["commit", "-qm", "base packages"])?;

        // Commit 2: author B edits a subset of attributes so different lines
        // carry distinct true origins before the ignored formatting commits.
        let mut v2 = base.replace(
            "pkg_05 = callPackage ../by-name/pk/pkg_05/package.nix { };",
            "pkg_05 = callPackage ../by-name/pk/pkg_05/package.nix { enableTests = true; };",
        );
        v2 = v2.replace(
            "python312Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python312; });",
            "python312Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python312; overrides = self: super: { }; });",
        );
        fs::write(root.join("all-packages.nix"), &v2)?;
        git_in(root, &["commit", "-qam", "feature edits"])?;

        // Commit 3 (IGNORED #1): mass treefmt-style reformatting (multi-line
        // splits, indentation shifts, casing tweaks, pure insertion of a short
        // unblamable token and a moved line rescued by Pass 2 >= 10 bigrams).
        let mut v3 = String::from("{\n");
        // Pure insertion of a short line (< 10 bigrams -> unblamable) and a
        // copied/relocated long line (>= 10 bigrams -> Pass 2 rescue to distant_helper).
        v3.push_str("  # fmt\n");
        v3.push_str(
            "  relocated_helper = callPackage ../development/libraries/distant-helper-lib { inherit stdenv fetchFromGitHub; };\n",
        );
        for i in 0..18 {
            if i == 5 {
                v3.push_str(
                    "    pkg_05 = callPackage ../by-name/pk/pkg_05/package.nix {\n      enableTests = true;\n    };\n",
                );
            } else if i % 3 == 0 {
                // Multi-line reformat inside a wide 20+ line hunk to exercise
                // original-hunk center scaling and the ±10 search window.
                v3.push_str(&format!(
                    "    pkg_{i:02} =\n      callPackage ../by-name/pk/pkg_{i:02}/package.nix {{ }};\n"
                ));
            } else {
                v3.push_str(&format!(
                    "    pkg_{i:02} = callPackage ../by-name/pk/pkg_{i:02}/package.nix {{}};\n"
                ));
            }
        }
        v3.push_str("  anchor_mid = callPackage ../tools/anchor-mid.nix { };\n");
        // Reorder and reformat the three python package lines inside one hunk
        // so certainty-first DFS + in-place bigram subtraction matters.
        v3.push_str(
            "  python312Packages = recurseIntoAttrs (\n    callPackage ../top-level/python-packages.nix {\n      python = python312;\n      overrides = self: super: { };\n    }\n  );\n",
        );
        v3.push_str(
            "  python3Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python3; });\n",
        );
        v3.push_str(
            "  python311Packages = recurseIntoAttrs (callPackage ../top-level/python-packages.nix { python = python311; });\n",
        );
        v3.push_str("  \n");
        v3.push_str("}\n");
        fs::write(root.join("all-packages.nix"), &v3)?;
        git_in(root, &["commit", "-qam", "treefmt pass 1"])?;
        let ign1 = head_oid(root)?;

        // Commit 4 (IGNORED #2): chained second formatting pass tweaking
        // indentation and braces so lines traverse two ignored commits in a row.
        let v4 = v3
            .replace("  pkg_", "    pkg_")
            .replace("{};", "{ };")
            .replace("python311;", "python311; # py311");
        fs::write(root.join("all-packages.nix"), &v4)?;
        git_in(root, &["commit", "-qam", "treefmt pass 2"])?;
        let ign2 = head_oid(root)?;

        let ignore_revs = BTreeSet::from([ign1, ign2]);
        let repo = Repository::discover(root)?;
        for ignore_ws in [false, true] {
            let expected = git_rows(root, "all-packages.nix", ignore_ws, &ignore_revs)?;
            let actual = rgit_rows(&repo, b"all-packages.nix", ignore_ws, &ignore_revs)?;
            assert_eq!(
                actual, expected,
                "{hash} ignore_ws={ignore_ws}: nixpkgs fuzzy ignore-revs parity mismatch"
            );
            assert!(
                actual.iter().any(|r| r.ignored),
                "{hash} ignore_ws={ignore_ws}: fixture must exercise ignored attribution"
            );
            assert!(
                actual.iter().any(|r| r.unblamable),
                "{hash} ignore_ws={ignore_ws}: fixture must exercise unblamable lines"
            );
        }
    }
    Ok(())
}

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

fn mutate_lines(rng: &mut SplitMix64, lines: &mut Vec<String>, step: usize, reformat: bool) {
    if reformat {
        // Mass formatting / indentation / token-split / move mutation typical
        // of commits listed in `.git-blame-ignore-revs`.
        let mut next = Vec::with_capacity(lines.len() + 4);
        for (idx, line) in lines.iter().enumerate() {
            match rng.gen_range(6) {
                0 => next.push(format!("    {}", line.trim())),
                1 => next.push(line.replace(" = ", "  =  ").replace('{', "{ ")),
                2 if line.len() > 24 => {
                    let mid = line.len() / 2;
                    next.push(format!("  {}", line[..mid].trim_end()));
                    next.push(format!("    {}", line[mid..].trim_start()));
                }
                3 if idx + 1 < lines.len() => {
                    // Combine whitespace tweak with slight suffix token change.
                    next.push(format!("  {} /* f{step} */", line.trim()));
                }
                4 => {
                    // Pure short insertion (< 10 bigrams -> unblamable candidate).
                    next.push(line.clone());
                    next.push("  };".to_string());
                }
                _ => next.push(line.clone()),
            }
        }
        // Occasionally duplicate a long line far from its source (Pass 2 rescue).
        if !lines.is_empty() && rng.gen_range(2) == 0 {
            let pick = rng.gen_range(lines.len());
            let moved = format!("  moved_{step}_{}", lines[pick].trim());
            next.insert(0, moved);
        }
        // Occasionally delete a line to test hunk shrinking / pure deletions.
        if next.len() > 4 && rng.gen_range(2) == 0 {
            let drop_at = rng.gen_range(next.len());
            next.remove(drop_at);
        }
        *lines = next;
    } else {
        // Normal functional edit.
        let ops = 1 + rng.gen_range(3);
        for k in 0..ops {
            let mode = rng.gen_range(4);
            if mode == 0 && !lines.is_empty() {
                let idx = rng.gen_range(lines.len());
                lines[idx] = format!(
                    "  entry_{step}_{k} = buildPackage {{ name = \"pkg-{step}-{k}\"; version = \"{idx}\"; }};"
                );
            } else if mode == 1 {
                let idx = rng.gen_range(lines.len() + 1);
                lines.insert(
                    idx,
                    format!(
                        "  added_{step}_{k} = callPackage ../pkgs/item_{step}_{k}.nix {{ flag = true; }};"
                    ),
                );
            } else if mode == 2 && lines.len() > 3 {
                let idx = rng.gen_range(lines.len());
                lines.remove(idx);
            } else if !lines.is_empty() {
                let idx = rng.gen_range(lines.len());
                lines[idx] = format!("   {}   ", lines[idx].trim());
            }
        }
    }
}

#[test]
fn seeded_mbt_blame_w_ignore_revs_against_cgit() -> Result {
    // Exercise deterministic seeded histories across both SHA-1 and SHA-256
    // with linear chains, merges, chained ignored commits, whitespace edits,
    // pure insertions, deletions, and Pass-2 distant rescues.
    for (hash, seed) in [
        ("sha1", 0x5724_0001u64),
        ("sha1", 0x5724_0002u64),
        ("sha256", 0x5724_0003u64),
    ] {
        let mut rng = SplitMix64(seed);
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        let mut main_lines: Vec<String> = (0..14)
            .map(|i| {
                format!(
                    "  item_{i:02} = callPackage ../pkgs/item_{i:02}/default.nix {{ rev = {i}; }};"
                )
            })
            .collect();
        fs::write(
            root.join("target.nix"),
            format!("{}\n", main_lines.join("\n")),
        )?;
        git_in(root, &["add", "target.nix"])?;
        git_in(root, &["commit", "-qm", "root"])?;

        let mut ignore_revs = BTreeSet::new();
        for step in 1..=10usize {
            let do_merge = step == 4 || step == 8;
            if do_merge {
                // Create a side branch with its own functional + ignored edit
                // and merge it cleanly into main.
                let branch = format!("side-{step}");
                git_in(root, &["checkout", "-qb", &branch])?;
                let mut side_lines = main_lines.clone();
                side_lines.push(format!(
                    "  side_branch_{step} = callPackage ../pkgs/side_{step}.nix {{ enabled = true; }};"
                ));
                fs::write(
                    root.join("target.nix"),
                    format!("{}\n", side_lines.join("\n")),
                )?;
                git_in(root, &["commit", "-qam", &format!("side edit {step}")])?;

                // Ignored whitespace/format commit on side branch.
                mutate_lines(&mut rng, &mut side_lines, step * 10 + 1, true);
                fs::write(
                    root.join("target.nix"),
                    format!("{}\n", side_lines.join("\n")),
                )?;
                git_in(root, &["commit", "-qam", &format!("side fmt {step}")])?;
                ignore_revs.insert(head_oid(root)?);

                git_in(root, &["checkout", "-q", "main"])?;
                // Touch an unrelated file on main so the merge is a true 2-parent merge.
                fs::write(root.join("unrelated.txt"), format!("step {step}\n"))?;
                git_in(root, &["add", "unrelated.txt"])?;
                git_in(root, &["commit", "-qm", &format!("main unrelated {step}")])?;

                git_in(
                    root,
                    &[
                        "merge",
                        "--no-ff",
                        "-X",
                        "theirs",
                        "-qm",
                        &format!("merge {branch}"),
                        &branch,
                    ],
                )?;
                main_lines = fs::read_to_string(root.join("target.nix"))?
                    .lines()
                    .map(String::from)
                    .collect();
                if step == 8 {
                    // Also test ignoring a merge commit itself!
                    ignore_revs.insert(head_oid(root)?);
                }
            } else {
                let reformat = matches!(step, 2 | 3 | 6 | 9);
                mutate_lines(&mut rng, &mut main_lines, step, reformat);
                fs::write(
                    root.join("target.nix"),
                    format!("{}\n", main_lines.join("\n")),
                )?;
                git_in(root, &["commit", "-qam", &format!("step {step}")])?;
                if reformat {
                    ignore_revs.insert(head_oid(root)?);
                }
            }
        }

        let repo = Repository::discover(root)?;
        for ignore_ws in [false, true] {
            let expected = git_rows(root, "target.nix", ignore_ws, &ignore_revs)?;
            let actual = rgit_rows(&repo, b"target.nix", ignore_ws, &ignore_revs)?;
            assert_eq!(
                actual, expected,
                "{hash} seed={seed:#x} ignore_ws={ignore_ws}: MBT blame mismatch against C Git"
            );
        }
    }
    Ok(())
}

#[test]
fn unindexed_first_parent_and_ignore_revs_linear_scaling_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut tree_scans = Vec::new();
        let mut object_reads = Vec::new();
        for n in [32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_repo(root, hash)?;

            fs::create_dir_all(root.join("a/b/c"))?;
            let base: String = (0..n)
                .map(|i| {
                    format!(
                        "  attr_{i:03} = callPackage ../by-name/at/attr_{i:03}/package.nix {{ idx = {i}; }};\n"
                    )
                })
                .collect();
            fs::write(root.join("a/b/c/target.nix"), &base)?;
            fs::write(root.join("other.txt"), "0\n")?;
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "base"])?;

            // Ignored formatting commit touching all `n` lines of target.nix.
            let reformatted: String = (0..n)
                .map(|i| {
                    format!(
                        "    attr_{i:03} = callPackage ../by-name/at/attr_{i:03}/package.nix {{ idx = {i}; fmt = true; }};\n"
                    )
                })
                .collect();
            fs::write(root.join("a/b/c/target.nix"), &reformatted)?;
            git_in(root, &["commit", "-qam", "reformat all n lines"])?;
            let ignored = head_oid(root)?;

            // `n` unrelated commits (no commit-graph!) exercising the unindexed
            // first-parent fast loop + leaf/component tree caches.
            for step in 1..=n {
                fs::write(root.join("other.txt"), format!("{step}\n"))?;
                git_in(root, &["commit", "-qam", &format!("unrelated {step}")])?;
            }
            git_in(root, &["repack", "-adq"])?;

            let ignore_revs = BTreeSet::from([ignored]);
            let expected = git_rows(root, "a/b/c/target.nix", true, &ignore_revs)?;

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let actual = rgit_rows(&repo, b"a/b/c/target.nix", true, &ignore_revs)?;
            let counts = hotpath_counters();
            tree_scans.push(counts.blame_tree_scans);
            object_reads.push(counts.object_reads);

            assert_eq!(
                actual, expected,
                "{hash} n={n}: unindexed blame -w --ignore-rev must match C Git"
            );
        }
        // Strict O(n) scaling across n=32, 64, 128 (4n must stay well below quadratic).
        assert!(
            tree_scans[2] <= tree_scans[0] * 5 + 32,
            "{hash}: blame_tree_scans scaled super-linearly across n/2n/4n: {tree_scans:?}"
        );
        assert!(
            object_reads[2] <= object_reads[0] * 5 + 64,
            "{hash}: object_reads scaled super-linearly across n/2n/4n: {object_reads:?}"
        );
    }
    Ok(())
}

/// Pin deterministic sub-quadratic fuzzy comparison work counts (`n`/`2n`/`4n`)
/// for BOTH Pass 1 (whole-file equal-certainty case-change hunk) and Pass 2
/// (per-line insertions sharing common boilerplate across `n` separate hunks),
/// while verifying 100% parity with black-box C Git.
#[test]
fn fuzzy_ignore_revs_pass1_and_pass2_scale_subquadratically_with_git_parity() -> Result {
    let mut pass1_cmp = Vec::new();
    let mut pass2_cmp = Vec::new();
    for n in [128usize, 256, 512] {
        // 1. Pass 1: single whole-file equal-certainty hunk (uniform formatting change).
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_repo(root, "sha1")?;
            let orig: String = (0..n)
                .map(|i| {
                    format!(
                        "  pkg_item_{i:04} = callPackage ../by-name/p/pkg_item_{i:04}/package.nix {{ idx = {i}; }};\n"
                    )
                })
                .collect();
            fs::write(root.join("all.nix"), &orig)?;
            git_in(root, &["add", "all.nix"])?;
            git_in(root, &["commit", "-qm", "base"])?;

            let reformatted: String = (0..n)
                .map(|i| {
                    format!(
                        "  pkg_item_{i:04} = callPackage ../by-name/p/pkg_item_{i:04}/package.nix {{ idx = {i}; fmt = 1; }};\n"
                    )
                })
                .collect();
            fs::write(root.join("all.nix"), &reformatted)?;
            git_in(root, &["commit", "-qam", "reformat whole file"])?;
            let ignored = BTreeSet::from([head_oid(root)?]);

            let expected = git_rows(root, "all.nix", false, &ignored)?;
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let actual = rgit_rows(&repo, b"all.nix", false, &ignored)?;
            let counts = hotpath_counters();
            assert_eq!(actual, expected, "Pass 1 n={n}: blame mismatch vs C Git");
            assert!(
                counts.blame_fuzzy_comparisons > 0,
                "Pass 1 n={n}: expected non-zero blame_fuzzy_comparisons"
            );
            pass1_cmp.push(counts.blame_fuzzy_comparisons);
        }

        // 2. Pass 2: `n` separate pure-insertion hunks (one inserted line after
        //    every original line) with shared boilerplate + distinct per-line tag.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_repo(root, "sha1")?;
            let tag_of = |i: usize| -> String {
                // Distinct realistic multi-bigram package identifier (6+ rare
                // bigrams per line) embedded inside shared boilerplate.
                const ALPH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
                let a = ALPH[(i / 36) % 36] as char;
                let b = ALPH[i % 36] as char;
                let c = ALPH[(i / 19 + 7) % 36] as char;
                let d = ALPH[(i * 13 + 3) % 36] as char;
                let e = ALPH[(i / 11 + 17) % 36] as char;
                let f = ALPH[(i * 29 + 11) % 36] as char;
                format!("pkg_{a}{b}{c}{d}{e}{f}_{b}{d}{f}{a}")
            };
            let orig: String = (0..n)
                .map(|i| {
                    let tag = tag_of(i);
                    format!(
                        "  entry_{tag} = callPackage ../pkgs/shared-boilerplate/entry_{tag}.nix {{ rev = {i}; }};\n"
                    )
                })
                .collect();
            fs::write(root.join("inserted.nix"), &orig)?;
            git_in(root, &["add", "inserted.nix"])?;
            git_in(root, &["commit", "-qm", "base"])?;

            let mut expanded = String::new();
            for i in 0..n {
                let tag = tag_of(i);
                expanded.push_str(&format!(
                    "  entry_{tag} = callPackage ../pkgs/shared-boilerplate/entry_{tag}.nix {{ rev = {i}; }};\n"
                ));
                expanded.push_str(&format!(
                    "  entry_{tag}_extra = callPackage ../pkgs/shared-boilerplate/entry_{tag}.nix {{ extra = {i}; }};\n"
                ));
            }
            fs::write(root.join("inserted.nix"), &expanded)?;
            git_in(root, &["commit", "-qam", "insert after every line"])?;
            let ignored = BTreeSet::from([head_oid(root)?]);

            let expected = git_rows(root, "inserted.nix", false, &ignored)?;
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let actual = rgit_rows(&repo, b"inserted.nix", false, &ignored)?;
            let counts = hotpath_counters();
            assert_eq!(actual, expected, "Pass 2 n={n}: blame mismatch vs C Git");
            assert!(
                counts.blame_fuzzy_comparisons > 0,
                "Pass 2 n={n}: expected non-zero blame_fuzzy_comparisons"
            );
            pass2_cmp.push(counts.blame_fuzzy_comparisons);
        }
    }
    // Quadratic growth at 4x N would be ~16x; segment-tree Pass 1 and
    // prefix-filtered Pass 2 must stay strictly sub-quadratic (<= 8x).
    assert!(
        pass1_cmp[2] <= pass1_cmp[0] * 8 + 256,
        "Pass 1 blame_fuzzy_comparisons grew quadratically across n/2n/4n: {pass1_cmp:?}"
    );
    assert!(
        pass2_cmp[2] <= pass2_cmp[0] * 8 + 256,
        "Pass 2 blame_fuzzy_comparisons grew quadratically across n/2n/4n: {pass2_cmp:?}"
    );
    Ok(())
}
