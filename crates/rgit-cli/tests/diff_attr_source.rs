//! Differential parity and seeded MBT tests for `diff` attribute sources:
//! `--attr-source`, `GIT_ATTR_SOURCE`, `attr.tree`, `core.attributesFile`,
//! `info/attributes`, and full-stack `diff.<driver>.*` config (PWR-1008).
use crate::support::{Result, git, git_command, in_process, rgit};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

const C_SOURCE: &str = "\
static void cifs_prepare_write(int x)
{
\tif (x)
\t\tgoto retry;
retry:
\t/* filler 1 */
\t/* filler 2 */
\t/* filler 3 */
\t/* filler 4 */
\t/* filler 5 */
\treturn; /* old */
}

struct bpf_prog *bpf_int_jit_compile(void)
{
out_free_hdr:
\t/* filler 1 */
\t/* filler 2 */
\t/* filler 3 */
\t/* filler 4 */
\t/* filler 5 */
\treturn 0; /* old */
}
";

const DTS_SOURCE: &str = "\
/ {
\tcamcc: clock-controller@ade0000 {
\t\tcompatible = \"qcom,camcc\";
\t\treg = <0x0ade0000 0x10000>;
\t\t/* filler 1 */
\t\t/* filler 2 */
\t\t/* filler 3 */
\t\t/* filler 4 */
\t\tstatus = \"old\";
\t};
};
";

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

fn runs(default: u64) -> Result<u64> {
    Ok(std::env::var("RGIT_MBT_RUNS")
        .ok()
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(default))
}

fn init_repo(hash: &str, ref_format: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    git(
        dir.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            &format!("--ref-format={ref_format}"),
        ],
    )?;
    git(dir.path(), &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn run_pair(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<(Output, Output)> {
    let mut gcmd = git_command(root);
    gcmd.env("LC_ALL", "C")
        .env_remove("GIT_ATTR_SOURCE")
        .args(args);
    let mut rcmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    rcmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_ATTR_SOURCE");
    for (k, v) in envs {
        gcmd.env(k, v);
        rcmd.env(k, v);
    }
    let expected = gcmd.output()?;
    let actual = in_process(&rcmd, &[])?;
    Ok((expected, actual))
}

fn assert_same_output(
    root: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    label: &str,
) -> Result<Vec<u8>> {
    let (expected, actual) = run_pair(root, args, envs)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label}: {args:?} envs={envs:?}\ngit={expected:?}\nrgit={actual:?}"
    );
    if expected.status.success() {
        assert_eq!(actual.stderr, expected.stderr, "{label}: {args:?}");
        assert!(
            actual.stdout == expected.stdout,
            "{label}: {args:?} envs={envs:?}\n--- git ---\n{}\n--- rgit ---\n{}",
            String::from_utf8_lossy(&expected.stdout),
            String::from_utf8_lossy(&actual.stdout)
        );
    } else {
        assert!(
            actual.stdout.is_empty(),
            "{label}: expected empty stdout on error: {}",
            String::from_utf8_lossy(&actual.stdout)
        );
    }
    Ok(actual.stdout)
}

fn hunk_headings(patch: &[u8]) -> Vec<String> {
    patch
        .split(|&byte| byte == b'\n')
        .filter(|line| line.starts_with(b"@@ "))
        .map(|line| {
            let line = String::from_utf8_lossy(line);
            let (_, heading) = line[3..].split_once("@@").unwrap_or_default();
            heading.to_owned()
        })
        .collect()
}

#[test]
fn bare_and_worktree_attr_tree_sources_match_git() -> Result {
    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = init_repo(hash, ref_format)?;
        let wt = dir.path().join("wt");
        let bare = dir.path().join("bare.git");
        fs::create_dir(&wt)?;
        git(
            &wt,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                &format!("--ref-format={ref_format}"),
            ],
        )?;
        git(&wt, &["config", "core.autocrlf", "false"])?;
        fs::create_dir_all(wt.join("arch/arm64/boot/dts"))?;
        fs::create_dir_all(wt.join("fs/smb"))?;
        fs::write(
            wt.join(".gitattributes"),
            "*.[ch] diff=cpp\n*.dts diff=dts\n*.dts[io] diff=dts\n*.bin -diff\n",
        )?;
        fs::write(wt.join("fs/smb/.gitattributes"), "plain.c !diff\n")?;
        fs::write(wt.join("fs/smb/io.c"), C_SOURCE)?;
        fs::write(wt.join("fs/smb/plain.c"), C_SOURCE)?;
        fs::write(wt.join("arch/arm64/boot/dts/camcc.dtsi"), DTS_SOURCE)?;
        fs::write(wt.join("data.bin"), "alpha\n")?;
        git(&wt, &["add", "."])?;
        git(&wt, &["commit", "-qm", "one"])?;
        git(&wt, &["tag", "one"])?;
        git(
            &wt,
            &["tag", "-a", "atag-commit", "-m", "commit tag", "one"],
        )?;
        let tree_oid = String::from_utf8(git(&wt, &["rev-parse", "one^{tree}"])?.stdout)?
            .trim()
            .to_owned();
        let blob_oid = String::from_utf8(git(&wt, &["rev-parse", "one:fs/smb/io.c"])?.stdout)?
            .trim()
            .to_owned();
        git(
            &wt,
            &["tag", "-a", "atag-tree", "-m", "tree tag", &tree_oid],
        )?;

        fs::write(wt.join("fs/smb/io.c"), C_SOURCE.replace("old", "new"))?;
        fs::write(wt.join("fs/smb/plain.c"), C_SOURCE.replace("old", "new"))?;
        fs::write(
            wt.join("arch/arm64/boot/dts/camcc.dtsi"),
            DTS_SOURCE.replace("old", "new"),
        )?;
        fs::write(wt.join("data.bin"), "beta\n")?;
        git(&wt, &["add", "."])?;
        git(&wt, &["commit", "-qm", "two"])?;
        git(&wt, &["tag", "two"])?;

        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                wt.to_str().ok_or("wt path")?,
                bare.to_str().ok_or("bare path")?,
            ],
        )?;

        let label = format!("{hash}/{ref_format}");

        // Plain bare repo matches Git 2.56.0 (no implicit HEAD .gitattributes).
        let plain = assert_same_output(
            &bare,
            &["diff", "one", "two"],
            &[],
            &format!("{label} bare plain"),
        )?;
        let plain_headings = hunk_headings(&plain);
        assert!(
            plain_headings.iter().any(|h| h == " retry:"),
            "{label} expected default matcher on bare plain: {plain_headings:?}"
        );

        // Explicit attr.tree / --attr-source / GIT_ATTR_SOURCE load HEAD .gitattributes:
        // C goto labels are skipped, DTS nodes are selected, nested !diff overrides root,
        // and -diff forces binary even on tree-to-tree diffs and --stat.
        let attr_file = dir.path().join("global.attrs");
        fs::write(&attr_file, "*.[ch] diff=rust\n*.dts diff=cpp\n")?;
        let attr_file_arg = format!("core.attributesFile={}", attr_file.display());

        for (case, args, envs) in [
            (
                "config attr.tree=HEAD",
                vec!["-c", "attr.tree=HEAD", "diff", "one", "two"],
                vec![],
            ),
            (
                "--attr-source=HEAD",
                vec!["--attr-source=HEAD", "diff", "one", "two"],
                vec![],
            ),
            (
                "--attr-source SPACE HEAD",
                vec!["--attr-source", "HEAD", "diff", "one", "two"],
                vec![],
            ),
            (
                "GIT_ATTR_SOURCE=HEAD",
                vec!["diff", "one", "two"],
                vec![("GIT_ATTR_SOURCE", "HEAD")],
            ),
            (
                "--attr-source=atag-commit",
                vec!["--attr-source=atag-commit", "diff", "one", "two"],
                vec![],
            ),
            (
                "--attr-source=atag-tree",
                vec!["--attr-source=atag-tree", "diff", "one", "two"],
                vec![],
            ),
            (
                "--attr-source=tree_oid",
                vec!["--attr-source", &tree_oid, "diff", "one", "two"],
                vec![],
            ),
            (
                "--attr-source overrides bad GIT_ATTR_SOURCE",
                vec!["--attr-source=HEAD", "diff", "one", "two"],
                vec![("GIT_ATTR_SOURCE", "missing")],
            ),
            (
                "--attr-source overrides bad attr.tree",
                vec![
                    "--attr-source=HEAD",
                    "-c",
                    "attr.tree=missing",
                    "diff",
                    "one",
                    "two",
                ],
                vec![],
            ),
            (
                "repeated --attr-source last wins",
                vec![
                    "--attr-source=missing",
                    "--attr-source=HEAD",
                    "diff",
                    "one",
                    "two",
                ],
                vec![],
            ),
            (
                "GIT_ATTR_SOURCE overrides bad attr.tree",
                vec!["-c", "attr.tree=missing", "diff", "one", "two"],
                vec![("GIT_ATTR_SOURCE", "HEAD")],
            ),
            (
                "attr.tree overrides core.attributesFile",
                vec![
                    "-c",
                    &attr_file_arg,
                    "-c",
                    "attr.tree=HEAD",
                    "diff",
                    "one",
                    "two",
                ],
                vec![],
            ),
        ] {
            let patch = assert_same_output(&bare, &args, &envs, &format!("{label} {case}"))?;
            let headings = hunk_headings(&patch);
            assert_eq!(
                headings,
                vec![
                    " camcc: clock-controller@ade0000 {",
                    " static void cifs_prepare_write(int x)",
                    " struct bpf_prog *bpf_int_jit_compile(void)",
                    " retry:",
                    " out_free_hdr:",
                ],
                "{label} {case}: {headings:?}"
            );
            assert!(
                String::from_utf8_lossy(&patch)
                    .contains("Binary files a/data.bin and b/data.bin differ"),
                "{label} {case}: expected -diff binary patch"
            );
        }

        // `--stat` respects `-diff` from attr.tree and fails on bad --attr-source.
        assert_same_output(
            &bare,
            &["-c", "attr.tree=HEAD", "diff", "--stat", "one", "two"],
            &[],
            &format!("{label} bare stat attr.tree"),
        )?;
        assert_same_output(
            &bare,
            &["--attr-source=missing", "diff", "--stat", "one", "two"],
            &[],
            &format!("{label} bare stat bad attr-source"),
        )?;
        assert_same_output(
            &bare,
            &["--attr-source=missing", "diff", "--name-only", "one", "two"],
            &[],
            &format!("{label} bare name-only bad attr-source"),
        )?;
        assert_same_output(
            &bare,
            &["--attr-source=missing", "diff", "one", "one"],
            &[],
            &format!("{label} bare empty diff bad attr-source"),
        )?;

        // core.attributesFile applies in bare repos, and info/attributes overrides attr.tree.
        assert_same_output(
            &bare,
            &["-c", &attr_file_arg, "diff", "one", "two"],
            &[],
            &format!("{label} bare core.attributesFile"),
        )?;
        assert_same_output(
            &bare,
            &[
                "-c",
                "attr.tree=HEAD",
                "-c",
                "diff.cpp.xfuncname=^retry:",
                "diff",
                "one",
                "two",
            ],
            &[],
            &format!("{label} bare -c xfuncname"),
        )?;
        fs::create_dir_all(bare.join("info"))?;
        fs::write(bare.join("info/attributes"), "fs/smb/io.c !diff\n")?;
        assert_same_output(
            &bare,
            &["-c", "attr.tree=HEAD", "diff", "one", "two"],
            &[],
            &format!("{label} bare info overrides attr.tree"),
        )?;
        fs::remove_file(bare.join("info/attributes"))?;

        // Invalid / empty / blob / unborn edge cases.
        for (case, args, envs) in [
            (
                "bare attr.tree=missing",
                vec!["-c", "attr.tree=missing", "diff", "one", "two"],
                vec![],
            ),
            (
                "bare attr.tree=empty",
                vec!["-c", "attr.tree=", "diff", "one", "two"],
                vec![],
            ),
            (
                "bare --attr-source=empty",
                vec!["--attr-source=", "diff", "one", "two"],
                vec![],
            ),
            (
                "bare GIT_ATTR_SOURCE=empty",
                vec!["diff", "one", "two"],
                vec![("GIT_ATTR_SOURCE", "")],
            ),
            (
                "bare --attr-source=blob",
                vec!["--attr-source", &blob_oid, "diff", "one", "two"],
                vec![],
            ),
            (
                "bare -c attr.tree=blob",
                vec!["-c", &format!("attr.tree={blob_oid}"), "diff", "one", "two"],
                vec![],
            ),
        ] {
            assert_same_output(&bare, &args, &envs, &format!("{label} {case}"))?;
        }

        // Unsupported repo-local `core.attributesFile` pointing outside the repository is
        // refused explicitly (never silently dropped while controlling binary/text output),
        // while a missing relative file stays absent.
        git(&bare, &["config", "core.attributesFile", "absent"])?;
        assert_same_output(
            &bare,
            &["diff", "one", "two"],
            &[],
            &format!("{label} bare missing core.attributesFile"),
        )?;
        git(&bare, &["config", "core.attributesFile", "../outside"])?;
        let refused = rgit(&bare, &["diff", "one", "two"])?;
        assert_eq!(
            refused.status.code(),
            Some(128),
            "{label} unsupported core.attributesFile should exit 128: {refused:?}"
        );
        assert!(refused.stdout.is_empty());
        git(&bare, &["config", "--unset", "core.attributesFile"])?;

        // Unborn HEAD in bare repo: attr.tree=HEAD succeeds cleanly, --attr-source=HEAD fails 128.
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/unborn"])?;
        assert_same_output(
            &bare,
            &["-c", "attr.tree=HEAD", "diff", "one", "two"],
            &[],
            &format!("{label} unborn attr.tree=HEAD"),
        )?;
        assert_same_output(
            &bare,
            &["--attr-source=HEAD", "diff", "one", "two"],
            &[],
            &format!("{label} unborn --attr-source=HEAD"),
        )?;
        assert_same_output(
            &bare,
            &["diff", "one", "two"],
            &[("GIT_ATTR_SOURCE", "HEAD")],
            &format!("{label} unborn GIT_ATTR_SOURCE=HEAD"),
        )?;

        // Worktree repo: --attr-source / attr.tree override modified worktree and index `.gitattributes`.
        fs::write(
            wt.join(".gitattributes"),
            "*.[ch] !diff\n*.dtsi !diff\n*.bin diff\n",
        )?;
        git(&wt, &["add", ".gitattributes"])?;
        fs::write(wt.join("fs/smb/io.c"), C_SOURCE.replace("old", "wt-edit"))?;
        for (case, args, envs) in [
            (
                "wt plain (overridden in wt)",
                vec!["diff", "one", "two"],
                vec![],
            ),
            (
                "wt attr.tree=HEAD trees",
                vec!["-c", "attr.tree=HEAD", "diff", "one", "two"],
                vec![],
            ),
            (
                "wt --attr-source=HEAD trees",
                vec!["--attr-source=HEAD", "diff", "one", "two"],
                vec![],
            ),
            (
                "wt attr.tree=HEAD cached",
                vec!["-c", "attr.tree=HEAD", "diff", "--cached", "one"],
                vec![],
            ),
            (
                "wt attr.tree=HEAD worktree",
                vec!["-c", "attr.tree=HEAD", "diff"],
                vec![],
            ),
            (
                "wt attr.tree=missing falls back to wt",
                vec!["-c", "attr.tree=missing", "diff", "one", "two"],
                vec![],
            ),
            (
                "wt --attr-source=blob uses empty tree",
                vec!["--attr-source", &blob_oid, "diff", "one", "two"],
                vec![],
            ),
        ] {
            assert_same_output(&wt, &args, &envs, &format!("{label} {case}"))?;
        }
    }
    Ok(())
}

#[test]
fn non_blob_gitattributes_in_attr_tree_are_safely_ignored() -> Result {
    let dir = init_repo("sha1", "files")?;
    let root = dir.path();
    fs::write(root.join("a.c"), C_SOURCE)?;
    fs::write(root.join("sub_a.c"), C_SOURCE)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "one"])?;
    git(root, &["tag", "one"])?;
    fs::write(root.join("a.c"), C_SOURCE.replace("old", "new"))?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "two"])?;
    git(root, &["tag", "two"])?;

    let rules_blob = {
        use std::io::Write;
        let mut child = git_command(root)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(b"*.c diff=cpp\n")?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        String::from_utf8(out.stdout)?.trim().to_owned()
    };
    let head_commit = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let empty_tree = String::from_utf8(git(root, &["mktree"])?.stdout)?
        .trim()
        .to_owned();

    let symlink_target_blob = {
        use std::io::Write;
        let mut child = git_command(root)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(b"target_rules")?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        String::from_utf8(out.stdout)?.trim().to_owned()
    };

    // Build synthetic trees where `.gitattributes` is:
    // 1. a symlink (120000) pointing to `target_rules` (which holds `*.c diff=cpp`)
    // 2. a directory/subtree (040000)
    // 3. a gitlink (160000)
    for (kind, entry_line) in [
        (
            "symlink",
            format!(
                "100644 blob {rules_blob}\ttarget_rules\n120000 blob {symlink_target_blob}\t.gitattributes\n"
            ),
        ),
        (
            "directory",
            format!("040000 tree {empty_tree}\t.gitattributes\n"),
        ),
        (
            "gitlink",
            format!("160000 commit {head_commit}\t.gitattributes\n"),
        ),
    ] {
        use std::io::Write;
        let mut child = git_command(root)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(entry_line.as_bytes())?;
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{kind}: {out:?}");
        let tree_id = String::from_utf8(out.stdout)?.trim().to_owned();
        let patch = assert_same_output(
            root,
            &["--attr-source", &tree_id, "diff", "one", "two", "--", "a.c"],
            &[],
            &format!("non-blob .gitattributes ({kind})"),
        )?;
        assert_eq!(
            hunk_headings(&patch),
            vec![" retry:", " out_free_hdr:"],
            "{kind} .gitattributes must be ignored"
        );
    }

    // Even if a forged 120000 symlink payload itself contains attribute syntax,
    // rgit refuses to treat non-regular tree modes as `.gitattributes`.
    {
        use std::io::Write;
        let mut child = git_command(root)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        writeln!(
            child.stdin.take().ok_or("stdin")?,
            "120000 blob {rules_blob}\t.gitattributes"
        )?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let tree_id = String::from_utf8(out.stdout)?.trim().to_owned();
        let out = rgit(
            root,
            &["--attr-source", &tree_id, "diff", "one", "two", "--", "a.c"],
        )?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            hunk_headings(&out.stdout),
            vec![" retry:", " out_free_hdr:"],
            "forged 120000 symlink .gitattributes must be ignored by rgit"
        );
    }

    // Executable regular file (100755) `.gitattributes` IS honored by Git.
    {
        use std::io::Write;
        let mut child = git_command(root)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        writeln!(
            child.stdin.take().ok_or("stdin")?,
            "100755 blob {rules_blob}\t.gitattributes"
        )?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let tree_id = String::from_utf8(out.stdout)?.trim().to_owned();
        let patch = assert_same_output(
            root,
            &["--attr-source", &tree_id, "diff", "one", "two", "--", "a.c"],
            &[],
            "executable blob .gitattributes",
        )?;
        assert_eq!(
            hunk_headings(&patch),
            vec![
                " static void cifs_prepare_write(int x)",
                " struct bpf_prog *bpf_int_jit_compile(void)",
            ]
        );
    }

    // Space-separated `--attr-source HEAD` also works for `check-attr`.
    let res = rgit(root, &["--attr-source", "HEAD", "check-attr", "-a", "a.c"])?;
    assert!(res.status.success(), "{res:?}");
    Ok(())
}

#[test]
fn seeded_diff_attr_sources_mbt_matches_git() -> Result {
    let total = runs(16)?;
    let rules_pool = [
        "*.c diff=cpp\n",
        "*.c !diff\n",
        "*.c -diff\n",
        "*.c diff\n",
        "*.dtsi diff=dts\n",
        "*.dtsi !diff\n",
        "*.c diff=cpp\n*.dtsi diff=dts\n",
        "*.c diff=custom\n",
    ];
    for seed in 0..total {
        let mut rng = SplitMix64(seed ^ 0xA77A_5008_CAFE_BABEu64);
        let hash = if rng.chance(50) { "sha1" } else { "sha256" };
        let ref_format = if rng.chance(50) { "files" } else { "reftable" };
        let bare_mode = rng.chance(50);

        let dir = tempdir()?;
        let wt = dir.path().join("wt");
        fs::create_dir(&wt)?;
        git(
            &wt,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                &format!("--ref-format={ref_format}"),
            ],
        )?;
        git(&wt, &["config", "core.autocrlf", "false"])?;
        fs::create_dir_all(wt.join("d1/d2"))?;

        // Commit 1 (`one`)
        if rng.chance(80) {
            fs::write(
                wt.join(".gitattributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }
        if rng.chance(60) {
            fs::write(
                wt.join("d1/.gitattributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }
        if rng.chance(50) {
            fs::write(
                wt.join("d1/d2/.gitattributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }
        fs::write(wt.join("root.c"), C_SOURCE)?;
        fs::write(wt.join("d1/mid.c"), C_SOURCE)?;
        fs::write(wt.join("d1/d2/leaf.dtsi"), DTS_SOURCE)?;
        git(&wt, &["add", "."])?;
        git(&wt, &["commit", "-qm", "one"])?;
        git(&wt, &["tag", "one"])?;

        // Commit 2 (`two`) mutates code and optionally updates `.gitattributes`.
        if rng.chance(60) {
            fs::write(
                wt.join(".gitattributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }
        if rng.chance(50) {
            fs::write(
                wt.join("d1/d2/.gitattributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }
        fs::write(wt.join("root.c"), C_SOURCE.replace("old", "new"))?;
        fs::write(wt.join("d1/mid.c"), C_SOURCE.replace("old", "new"))?;
        fs::write(wt.join("d1/d2/leaf.dtsi"), DTS_SOURCE.replace("old", "new"))?;
        git(&wt, &["add", "."])?;
        git(&wt, &["commit", "-qm", "two"])?;
        git(&wt, &["tag", "two"])?;

        let target = if bare_mode {
            let bare = dir.path().join("bare.git");
            git(
                dir.path(),
                &[
                    "clone",
                    "-q",
                    "--bare",
                    wt.to_str().ok_or("wt")?,
                    bare.to_str().ok_or("bare")?,
                ],
            )?;
            bare
        } else {
            // Optionally diverge worktree `.gitattributes` from `HEAD`.
            if rng.chance(60) {
                fs::write(
                    wt.join(".gitattributes"),
                    rules_pool[rng.below(rules_pool.len())],
                )?;
            }
            wt
        };

        if rng.chance(40) {
            let info_dir = if bare_mode {
                target.join("info")
            } else {
                target.join(".git/info")
            };
            fs::create_dir_all(&info_dir)?;
            fs::write(
                info_dir.join("attributes"),
                rules_pool[rng.below(rules_pool.len())],
            )?;
        }

        let attr_file = dir.path().join("ext.attrs");
        let use_attr_file = rng.chance(40);
        if use_attr_file {
            fs::write(&attr_file, rules_pool[rng.below(rules_pool.len())])?;
        }

        let source_rev = match rng.below(4) {
            0 => "HEAD",
            1 => "one",
            2 => "two",
            _ => "missing-ref",
        };
        let selector = rng.below(5);
        let use_custom = rng.chance(40);
        let diff_mode = rng.below(3);

        let mut args: Vec<String> = Vec::new();
        let mut envs: Vec<(&str, String)> = Vec::new();
        if use_attr_file {
            args.push("-c".into());
            args.push(format!("core.attributesFile={}", attr_file.display()));
        }
        if use_custom {
            args.push("-c".into());
            args.push("diff.custom.xfuncname=^retry:".into());
        }
        match selector {
            0 => {}
            1 => {
                args.push("-c".into());
                args.push(format!("attr.tree={source_rev}"));
            }
            2 => {
                args.push(format!("--attr-source={source_rev}"));
            }
            3 => {
                envs.push(("GIT_ATTR_SOURCE", source_rev.into()));
            }
            _ => {
                // Both attr.tree and --attr-source; --attr-source must win.
                args.push("-c".into());
                args.push("attr.tree=missing-cfg".into());
                args.push("--attr-source".into());
                args.push(source_rev.into());
            }
        }
        args.push("diff".into());
        match diff_mode {
            0 => args.push("-U0".into()),
            1 => args.push("--stat".into()),
            _ => {}
        }
        args.push("one".into());
        args.push("two".into());

        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let label = format!(
            "seed={seed} hash={hash} ref={ref_format} bare={bare_mode} selector={selector} rev={source_rev} mode={diff_mode}"
        );
        assert_same_output(&target, &arg_refs, &env_refs, &label)?;
    }
    Ok(())
}
