//! Wave 23 Lane 2 CLI differential parity tests across SHA-1 and SHA-256 for:
//! - `PWR-1311`: `patch-id` form-feed (`0x0C`) / vertical-tab (`0x0B`) & streaming modes
//! - `PWR-1312`: non-linear `format-patch` (`--stdout`, `-o`, `--subject-prefix`, `-v`, `--base`, `--cover-letter`)
//! - `PWR-1314`: `request-pull` (`tags/<name>` prefix + annotated tag message separator/body block)
//!   and `merge-tree --write-tree -X <option>` (`rename-threshold`, `ours`, `theirs`, etc.)

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn run_fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    let status = child.wait()?;
    assert!(status.success(), "fast-import failed: {status}");
    Ok(())
}

fn rgit_cmd(
    root: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<std::process::Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C").arg(root).args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(bytes) = stdin_bytes {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(bytes)?;
        Ok(child.wait_with_output()?)
    } else {
        Ok(cmd.output()?)
    }
}

fn git_cmd_with_stdin(
    root: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<std::process::Output> {
    let mut cmd = git_command(root);
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(bytes) = stdin_bytes {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(bytes)?;
        Ok(child.wait_with_output()?)
    } else {
        Ok(cmd.output()?)
    }
}

fn assert_cli_parity(
    root: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    label: &str,
) -> Result {
    let git_out = git_cmd_with_stdin(root, args, stdin_bytes)?;
    let rgit_out = rgit_cmd(root, args, stdin_bytes)?;
    assert_eq!(
        rgit_out.status.code(),
        git_out.status.code(),
        "{label}: exit mismatch\ngit stderr: {}\nrgit stderr: {}",
        String::from_utf8_lossy(&git_out.stderr),
        String::from_utf8_lossy(&rgit_out.stderr)
    );
    assert_eq!(
        rgit_out.stdout,
        git_out.stdout,
        "{label}: stdout mismatch\ngit:\n{}\nrgit:\n{}",
        String::from_utf8_lossy(&git_out.stdout),
        String::from_utf8_lossy(&rgit_out.stdout)
    );
    Ok(())
}

#[test]
fn wave23_cli_patch_id_form_feed_and_modes_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;

        // Create commits containing lone form-feed (`\x0c`) and vertical-tab (`\x0b`) lines
        // mimicking Linux `arch/ia64/kernel/unwind.c`.
        fs::write(
            root.join("unwind.c"),
            b"int a(void) { return 1; }\n\x0c\nint b(void) { return 2; }\n\x0b\n\x0c\n",
        )?;
        git(root, &["add", "unwind.c"])?;
        git(root, &["commit", "-qm", "initial with form-feed"])?;

        fs::write(
            root.join("unwind.c"),
            b"int a(void) { return 10; }\nint b(void) { return 20; }\n",
        )?;
        git(root, &["add", "unwind.c"])?;
        git(root, &["commit", "-qm", "remove form-feed lines"])?;

        fs::write(
            root.join("unwind.c"),
            b"int a(void) { return 10; }\n\x0c\t \nint b(void) { return 30; }\n",
        )?;
        git(root, &["add", "unwind.c"])?;
        git(root, &["commit", "-qm", "reintroduce form-feed with ws"])?;

        let stream = git(root, &["log", "-p"])?.stdout;
        for flag in ["--stable", "--unstable", "--verbatim"] {
            assert_cli_parity(
                root,
                &["patch-id", flag],
                Some(&stream),
                &format!("{hash} patch-id {flag}"),
            )?;
        }
    }
    Ok(())
}

#[test]
fn wave23_cli_format_patch_non_linear_lkml_flags_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;

        // Build a 24-commit non-linear history with 3 merges across topic branches.
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter Alice <alice@example.org> 1700000000 +0000\ndata 4\nbase\n\
             M 100644 inline net/core.c\ndata 9\nint x=0;\n"
        )?;
        // Topic A (6 commits)
        let mut prev_a = 1usize;
        let mut mark = 2usize;
        for i in 1..=6 {
            let body = format!("int a_{i} = {i};\n");
            let msg =
                format!("net: topic-a patch {i}\n\nSigned-off-by: Alice <alice@example.org>\n");
            writeln!(
                stream,
                "commit refs/heads/topic-a\nmark :{mark}\ncommitter Alice <alice@example.org> {} +0000\ndata {}\n{msg}from :{prev_a}\n\
                 M 100644 inline net/a_{i}.c\ndata {}\n{body}",
                1700000000 + i * 20,
                msg.len(),
                body.len()
            )?;
            prev_a = mark;
            mark += 1;
        }
        // Mainline (6 commits interleaved in time)
        let mut prev_m = 1usize;
        for i in 1..=6 {
            let body = format!("int m_{i} = {i};\n");
            let msg = format!("net: main patch {i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter Alice <alice@example.org> {} +0000\ndata {}\n{msg}from :{prev_m}\n\
                 M 100644 inline net/m_{i}.c\ndata {}\n{body}",
                1700000005 + i * 20,
                msg.len(),
                body.len()
            )?;
            prev_m = mark;
            mark += 1;
        }
        // Merge 1: topic-a into main
        let merge1 = mark;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{merge1}\ncommitter Alice <alice@example.org> 1700000200 +0000\ndata 13\nMerge topic-a\nfrom :{prev_m}\nmerge :{prev_a}"
        )?;
        for i in 1..=6 {
            let body = format!("int a_{i} = {i};\n");
            writeln!(
                stream,
                "M 100644 inline net/a_{i}.c\ndata {}\n{body}",
                body.len()
            )?;
        }
        prev_m = merge1;
        mark += 1;

        // Topic B (6 commits off merge1)
        let mut prev_b = merge1;
        for i in 1..=6 {
            let body = format!("int b_{i} = {i};\n");
            let msg = format!("net: topic-b patch {i}\n");
            writeln!(
                stream,
                "commit refs/heads/topic-b\nmark :{mark}\ncommitter Alice <alice@example.org> {} +0000\ndata {}\n{msg}from :{prev_b}\n\
                 M 100644 inline net/b_{i}.c\ndata {}\n{body}",
                1700000210 + i * 15,
                msg.len(),
                body.len()
            )?;
            prev_b = mark;
            mark += 1;
        }
        // Merge 2 + 4 post-merge commits
        let merge2 = mark;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{merge2}\ncommitter Alice <alice@example.org> 1700000400 +0000\ndata 13\nMerge topic-b\nfrom :{prev_m}\nmerge :{prev_b}"
        )?;
        for i in 1..=6 {
            let body = format!("int b_{i} = {i};\n");
            writeln!(
                stream,
                "M 100644 inline net/b_{i}.c\ndata {}\n{body}",
                body.len()
            )?;
        }
        prev_m = merge2;
        mark += 1;
        for i in 1..=4 {
            let body = format!("int f_{i} = {i};\n");
            let msg = format!("net: final patch {i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter Alice <alice@example.org> {} +0000\ndata {}\n{msg}from :{prev_m}\n\
                 M 100644 inline net/f_{i}.c\ndata {}\n{body}",
                1700000410 + i * 10,
                msg.len(),
                body.len()
            )?;
            prev_m = mark;
            mark += 1;
        }
        run_fast_import(root, &stream)?;

        let base = String::from_utf8(git(root, &["rev-list", "--max-parents=0", "main"])?.stdout)?;
        let base = base.trim();
        let range = format!("{base}..main");

        for args in [
            vec!["format-patch", "--stdout", "--signature=SIG", &range],
            vec![
                "format-patch",
                "--stdout",
                "--signature=SIG",
                "--subject-prefix=PATCH net-next",
                "-v2",
                &range,
            ],
            vec![
                "format-patch",
                "--stdout",
                "--signature=SIG",
                &format!("--base={base}"),
                &range,
            ],
            vec!["format-patch", "--stdout", "--signature=SIG", "-8", "main"],
        ] {
            assert_cli_parity(root, &args, None, &format!("{hash} {args:?}"))?;
        }
        // Cover letter uses wall-clock Date on patch 00/22; normalize only the
        // first Date header so second boundaries never cause flaky failures.
        {
            let args = [
                "format-patch",
                "--stdout",
                "--signature=SIG",
                "--cover-letter",
                &range,
            ];
            let g = git_cmd_with_stdin(root, &args, None)?;
            let r = rgit_cmd(root, &args, None)?;
            assert_eq!(r.status.code(), g.status.code(), "{hash} cover-letter exit");
            let norm = |bytes: &[u8]| -> String {
                let mut replaced = false;
                String::from_utf8_lossy(bytes)
                    .split_inclusive('\n')
                    .map(|line| {
                        if !replaced && line.starts_with("Date: ") {
                            replaced = true;
                            "Date: <now>\n"
                        } else {
                            line
                        }
                    })
                    .collect()
            };
            assert_eq!(
                norm(&r.stdout),
                norm(&g.stdout),
                "{hash} cover-letter stdout"
            );
        }

        // Verify `-o <dir>` produces identical filenames and contents.
        let out_git = root.join("patches-git");
        let out_rgit = root.join("patches-rgit");
        let g = git_cmd_with_stdin(
            root,
            &[
                "format-patch",
                "--signature=SIG",
                "--subject-prefix=PATCH net-next",
                "-o",
                "patches-git",
                &range,
            ],
            None,
        )?;
        let r = rgit_cmd(
            root,
            &[
                "format-patch",
                "--signature=SIG",
                "--subject-prefix=PATCH net-next",
                "-o",
                "patches-rgit",
                &range,
            ],
            None,
        )?;
        assert!(g.status.success() && r.status.success());
        let g_names: Vec<String> = String::from_utf8(g.stdout)?
            .lines()
            .map(|l| l.replace("patches-git/", ""))
            .collect();
        let r_names: Vec<String> = String::from_utf8(r.stdout)?
            .lines()
            .map(|l| l.replace("patches-rgit/", ""))
            .collect();
        assert_eq!(r_names, g_names, "{hash} -o filenames mismatch");
        assert_eq!(r_names.len(), 22, "{hash} expected 22 non-merge patches");
        for name in &g_names {
            assert_eq!(
                fs::read(out_rgit.join(name))?,
                fs::read(out_git.join(name))?,
                "{hash} patch file {name} content mismatch"
            );
        }
    }
    Ok(())
}

#[test]
fn wave23_cli_request_pull_tag_prefix_and_body_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let bare = dir.path().join("remote.git");
        let work = dir.path().join("work");
        fs::create_dir_all(&bare)?;
        fs::create_dir_all(&work)?;
        git(&bare, &["init", "-q", "--bare", "--object-format", hash])?;
        git(&work, &["init", "-qb", "main", "--object-format", hash])?;

        fs::write(work.join("a.txt"), b"base\n")?;
        git(&work, &["add", "a.txt"])?;
        git(&work, &["commit", "-qm", "base"])?;
        let base = String::from_utf8(git(&work, &["rev-parse", "HEAD"])?.stdout)?;
        let base = base.trim().to_owned();

        fs::write(work.join("a.txt"), b"v1\n")?;
        git(&work, &["add", "a.txt"])?;
        git(&work, &["commit", "-qm", "change 1"])?;
        let head = String::from_utf8(git(&work, &["rev-parse", "HEAD"])?.stdout)?;
        let head = head.trim().to_owned();

        // Unsigned annotated tag, multi-paragraph annotated tag, empty annotated tag,
        // PGP-signed annotated tag, lightweight tag.
        git(&work, &["tag", "-a", "v6.13-rc1", "-m", "Linux 6.13-rc1"])?;
        git(
            &work,
            &[
                "tag",
                "-a",
                "v6.13-multi",
                "-m",
                "Linux 6.13-multi\n\nSecond paragraph.",
            ],
        )?;
        git(&work, &["tag", "-a", "v6.13-empty", "-m", ""])?;
        git(&work, &["tag", "v6.13-lw"])?;

        let raw_signed = format!(
            "object {head}\ntype commit\ntag v6.13-signed\ntagger Linus <linus@example.org> 1700000000 +0000\n\n\
             Linux 6.13-rc1\n-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEEfake\n-----END PGP SIGNATURE-----\n"
        );
        let signed_oid = String::from_utf8(
            git_cmd_with_stdin(
                &work,
                &["hash-object", "-t", "tag", "-w", "--stdin"],
                Some(raw_signed.as_bytes()),
            )?
            .stdout,
        )?;
        git(
            &work,
            &["update-ref", "refs/tags/v6.13-signed", signed_oid.trim()],
        )?;

        // Tag containing both a non-signature `-----BEGIN EXAMPLE-----` line
        // and an inline `-----BEGIN ` before a real PGP signature block (#6).
        let raw_tricky = format!(
            "object {head}\ntype commit\ntag v6.13-tricky\ntagger Linus <linus@example.org> 1700000000 +0000\n\n\
             Notes:\n-----BEGIN EXAMPLE-----\ninline -----BEGIN marker\nkeep this\n\
             -----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEEfake\n-----END PGP SIGNATURE-----\n"
        );
        let tricky_oid = String::from_utf8(
            git_cmd_with_stdin(
                &work,
                &["hash-object", "-t", "tag", "-w", "--stdin"],
                Some(raw_tricky.as_bytes()),
            )?
            .stdout,
        )?;
        git(
            &work,
            &["update-ref", "refs/tags/v6.13-tricky", tricky_oid.trim()],
        )?;

        let bare_str = bare.to_string_lossy().into_owned();
        git(
            &work,
            &[
                "push",
                "-q",
                &bare_str,
                "HEAD:refs/heads/main",
                "refs/tags/v6.13-rc1",
                "refs/tags/v6.13-multi",
                "refs/tags/v6.13-empty",
                "refs/tags/v6.13-lw",
                "refs/tags/v6.13-signed",
                "refs/tags/v6.13-tricky",
            ],
        )?;

        for end in [
            "v6.13-rc1",
            "refs/tags/v6.13-rc1",
            "v6.13-multi",
            "v6.13-empty",
            "v6.13-lw",
            "main",
            "refs/heads/main",
        ] {
            assert_cli_parity(
                &work,
                &["request-pull", &base, &bare_str, end],
                None,
                &format!("{hash} request-pull {end}"),
            )?;
        }
        for (end, expected_body) in [
            ("v6.13-signed", "Linux 6.13-rc1\n"),
            (
                "v6.13-tricky",
                "Notes:\n-----BEGIN EXAMPLE-----\ninline -----BEGIN marker\nkeep this\n",
            ),
        ] {
            let g = git_cmd_with_stdin(&work, &["request-pull", &base, &bare_str, end], None)?;
            let r = rgit_cmd(&work, &["request-pull", &base, &bare_str, end], None)?;
            assert_eq!(
                r.status.code(),
                g.status.code(),
                "{hash} request-pull {end}: exit mismatch"
            );
            assert_eq!(
                r.stderr, g.stderr,
                "{hash} request-pull {end}: stderr mismatch"
            );
            let r_out = String::from_utf8(r.stdout.clone())?;
            assert!(
                !r_out.contains("-----BEGIN PGP SIGNATURE-----"),
                "{hash} request-pull {end}: rgit must strip PGP signature:\n{r_out}"
            );
            let expected_block = format!(
                "----------------------------------------------------------------\n{expected_body}\n----------------------------------------------------------------\n"
            );
            assert!(
                r_out.contains(&expected_block),
                "{hash} request-pull {end}: missing expected body block:\n{r_out}"
            );
            // On macOS, stock BSD `sed` causes Git's `git-request-pull` shell script to
            // leave `-----BEGIN PGP SIGNATURE-----` blocks unstripped (while Linux and
            // Windows Git strip them). Enforce exact byte parity whenever Git strips the
            // signature, and exact parity on all non-signature bytes if macOS Git leaks it.
            let git_leaked_sig_on_macos = cfg!(target_os = "macos")
                && String::from_utf8_lossy(&g.stdout).contains("-----BEGIN PGP SIGNATURE-----");
            if !git_leaked_sig_on_macos {
                assert_eq!(
                    r.stdout,
                    g.stdout,
                    "{hash} request-pull {end}: stdout mismatch\ngit:\n{}\nrgit:\n{}",
                    String::from_utf8_lossy(&g.stdout),
                    r_out
                );
            } else {
                let g_text = String::from_utf8(g.stdout)?;
                let sig_start = g_text
                    .find("-----BEGIN PGP SIGNATURE-----")
                    .ok_or("missing PGP start marker in macOS git output")?;
                let sig_end_marker = "-----END PGP SIGNATURE-----\n";
                let sig_end = g_text
                    .find(sig_end_marker)
                    .ok_or("missing PGP end marker in macOS git output")?
                    + sig_end_marker.len();
                let normalized_git = format!("{}{}", &g_text[..sig_start], &g_text[sig_end..]);
                assert_eq!(
                    r_out, normalized_git,
                    "{hash} request-pull {end}: non-signature output mismatch on macOS"
                );
            }
        }
        assert_cli_parity(
            &work,
            &["request-pull", "-p", &base, &bare_str, "v6.13-rc1"],
            None,
            &format!("{hash} request-pull -p v6.13-rc1"),
        )?;
    }
    Ok(())
}

#[test]
fn wave23_cli_merge_tree_strategy_options_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;

        let mut base_lines = String::new();
        for i in 0..20 {
            base_lines.push_str(&format!("shared_line_{i:02}_unchanged_content\n"));
        }
        let mut renamed_lines = String::new();
        for i in 0..8 {
            renamed_lines.push_str(&format!("shared_line_{i:02}_unchanged_content\n"));
        }
        for i in 8..20 {
            renamed_lines.push_str(&format!("completely_rewritten_block_{i:02}_xyz\n"));
        }
        let mut modified_lines = base_lines.clone();
        modified_lines.push_str("side_b_appended_line\n");

        let c_base = "line1\norig\nline3\n";
        let c_ours = "line1\nOURS\nline3\n";
        let c_theirs = "line1\nTHEIRS\nline3\n";
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase\n\
             M 100644 inline old.c\ndata {}\n{base_lines}\
             M 100644 inline c.txt\ndata {}\n{c_base}",
            base_lines.len(),
            c_base.len()
        )?;
        writeln!(
            stream,
            "commit refs/heads/ours\nmark :2\ncommitter A <a@b.test> 1700000010 +0000\ndata 4\nours\nfrom :1\n\
             D old.c\n\
             M 100644 inline new.c\ndata {}\n{renamed_lines}\
             M 100644 inline c.txt\ndata {}\n{c_ours}",
            renamed_lines.len(),
            c_ours.len()
        )?;
        writeln!(
            stream,
            "commit refs/heads/theirs\nmark :3\ncommitter A <a@b.test> 1700000020 +0000\ndata 6\ntheirs\nfrom :1\n\
             M 100644 inline old.c\ndata {}\n{modified_lines}\
             M 100644 inline c.txt\ndata {}\n{c_theirs}",
            modified_lines.len(),
            c_theirs.len()
        )?;
        run_fast_import(root, &stream)?;

        for args in [
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "rename-threshold=30",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-Xrename-threshold=30",
                "-Xours",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "--strategy-option=rename-threshold=30",
                "--strategy-option=theirs",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "no-renames",
                "-X",
                "ours",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "patience",
                "-X",
                "ours",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "histogram",
                "-X",
                "ours",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "ignore-space-change",
                "-X",
                "ours",
                "ours",
                "theirs",
            ],
            vec![
                "merge-tree",
                "--write-tree",
                "-X",
                "ignore-all-space",
                "-X",
                "theirs",
                "ours",
                "theirs",
            ],
        ] {
            assert_cli_parity(root, &args, None, &format!("{hash} {args:?}"))?;
        }

        // Unknown -X option must exit 128 just like C Git.
        let bad = rgit_cmd(
            root,
            &[
                "merge-tree",
                "--write-tree",
                "-X",
                "bogus-option",
                "ours",
                "theirs",
            ],
            None,
        )?;
        assert_eq!(bad.status.code(), Some(128), "{hash} invalid -X exit code");
    }
    Ok(())
}
