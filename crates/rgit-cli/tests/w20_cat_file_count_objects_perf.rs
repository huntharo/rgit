use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use crate::support::{Result, git, in_process, same};
use rgit_core::store::{
    hotpath_counters,
    odb::{odb_perf_counters, reset_odb_perf_counters},
    reset_hotpath_counters,
};

fn git_stdin(root: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
        .env("GIT_AUTHOR_NAME", "W20 CLI")
        .env("GIT_AUTHOR_EMAIL", "w20@example.invalid")
        .env("GIT_COMMITTER_NAME", "W20 CLI")
        .env("GIT_COMMITTER_EMAIL", "w20@example.invalid")
        .args(["-c", "gc.auto=0"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(mut handle) = child.stdin.take() {
        handle.write_all(stdin)?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "git {:?} failed: stderr={}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn rgit_cmd(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
        .args(args);
    cmd
}

fn deterministic_blob(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = vec![0u8; len];
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let word = state.to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    out
}

/// PWR-1241: CLI `cat-file --batch-check` and `--batch` fast paths preserve
/// byte-exact C Git parity across SHA-1/SHA-256, deltas, loose objects, missing
/// names, mixed refs, custom formats, `--filter`, `--buffer`, and `-Z`, while
/// enforcing zero payload inflation and zero CRC reads on `--batch-check`.
#[test]
fn cat_file_batch_check_and_batch_cli_parity_and_work_budgets() -> Result {
    for hash_name in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        let prefix = "shared-delta-line-for-cli-batch-test\n".repeat(120);
        let mut stream = Vec::new();
        for c in 0..40usize {
            let ts = 1_700_300_000 + c * 60;
            let msg = format!("c{c:02}\n");
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(stream, "committer W20 <w20@example.invalid> {ts} +0000")?;
            writeln!(stream, "data {}\n{msg}", msg.len())?;
            let content = format!("{prefix}tail-{c:02}\n");
            writeln!(stream, "M 100644 inline file.txt")?;
            writeln!(stream, "data {}", content.len())?;
            stream.extend_from_slice(content.as_bytes());
            stream.push(b'\n');
        }
        writeln!(stream, "done")?;
        git_stdin(root, &["fast-import", "--quiet"], &stream)?;
        git(root, &["repack", "-adf", "--window=40", "--depth=20", "-q"])?;

        let loose_hex = String::from_utf8(git_stdin(
            root,
            &["hash-object", "-w", "--stdin"],
            b"loose-cli-batch-blob\n",
        )?)?;
        let raw_oids = String::from_utf8(
            git(
                root,
                &["rev-list", "--all", "--objects", "--no-object-names"],
            )?
            .stdout,
        )?;
        let mut lines: Vec<String> = raw_oids.lines().map(str::to_owned).collect();
        lines.push(loose_hex.trim().to_owned());
        let missing = if hash_name == "sha1" {
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        } else {
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        };
        lines.push(missing.to_owned());
        // Include uppercase hex OID in the pure-OID batch.
        if let Some(first) = lines.first().cloned() {
            lines.push(first.to_ascii_uppercase());
        }
        let pure_oid_input = format!("{}\n", lines.join("\n"));

        // 1a. Pure exact-OID `--batch-check` with strict zero-inflation / zero-CRC gate.
        let expected_pure = git_stdin(
            root,
            &["cat-file", "--batch-check"],
            pure_oid_input.as_bytes(),
        )?;
        reset_hotpath_counters();
        reset_odb_perf_counters();
        let actual_pure = in_process(
            &rgit_cmd(root, &["cat-file", "--batch-check"]),
            pure_oid_input.as_bytes(),
        )?;
        let hot = hotpath_counters();
        let odb = odb_perf_counters();
        assert!(actual_pure.status.success());
        assert_eq!(
            actual_pure.stdout, expected_pure,
            "{hash_name}: pure-OID --batch-check"
        );
        assert_eq!(
            hot.pack_record_reads + odb.delta_applies + odb.point_crc_reads,
            0,
            "{hash_name}: pure-OID --batch-check must not inflate pack records or read CRCs: hot={hot:?} odb={odb:?}"
        );

        // 1b. Mixed chunk with symbolic ref + tree-path expression (`HEAD`, `HEAD:file.txt`).
        lines.push("HEAD".to_owned());
        lines.push("HEAD:file.txt".to_owned());
        let batch_input = format!("{}\n", lines.join("\n"));
        let expected_check =
            git_stdin(root, &["cat-file", "--batch-check"], batch_input.as_bytes())?;
        let actual_check = in_process(
            &rgit_cmd(root, &["cat-file", "--batch-check"]),
            batch_input.as_bytes(),
        )?;
        assert!(actual_check.status.success());
        assert_eq!(
            actual_check.stdout, expected_check,
            "{hash_name}: mixed --batch-check"
        );

        // 2. `--batch-check` with `--buffer` and `--filter=blob:none`.
        let expected_filt = git_stdin(
            root,
            &[
                "cat-file",
                "--batch-check",
                "--buffer",
                "--filter=blob:none",
            ],
            batch_input.as_bytes(),
        )?;
        let actual_filt = in_process(
            &rgit_cmd(
                root,
                &[
                    "cat-file",
                    "--batch-check",
                    "--buffer",
                    "--filter=blob:none",
                ],
            ),
            batch_input.as_bytes(),
        )?;
        assert!(actual_filt.status.success());
        assert_eq!(
            actual_filt.stdout, expected_filt,
            "{hash_name}: --filter=blob:none"
        );

        // 3. `--batch-check` with `%(rest)` and `-Z` NUL-delimited I/O.
        let rest_input: String = lines
            .iter()
            .take(20)
            .enumerate()
            .map(|(i, id)| format!("{id} tag-{i}\n"))
            .collect();
        let expected_rest = git_stdin(
            root,
            &[
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize) %(rest)",
            ],
            rest_input.as_bytes(),
        )?;
        let actual_rest = in_process(
            &rgit_cmd(
                root,
                &[
                    "cat-file",
                    "--batch-check=%(objectname) %(objecttype) %(objectsize) %(rest)",
                ],
            ),
            rest_input.as_bytes(),
        )?;
        assert!(actual_rest.status.success());
        assert_eq!(actual_rest.stdout, expected_rest, "{hash_name}: %(rest)");

        let nul_input: Vec<u8> = lines
            .iter()
            .take(20)
            .flat_map(|id| id.as_bytes().iter().copied().chain(std::iter::once(0u8)))
            .collect();
        let expected_nul = git_stdin(root, &["cat-file", "-Z", "--batch-check"], &nul_input)?;
        let actual_nul = in_process(
            &rgit_cmd(root, &["cat-file", "-Z", "--batch-check"]),
            &nul_input,
        )?;
        assert!(actual_nul.status.success());
        assert_eq!(actual_nul.stdout, expected_nul, "{hash_name}: -Z");

        // 4. Full-content `--batch` over exact OIDs (exercises `batch_stream_exact`).
        let exact_input = format!(
            "{}\n",
            lines
                .iter()
                .take(25)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        let expected_batch = git_stdin(root, &["cat-file", "--batch"], exact_input.as_bytes())?;
        let actual_batch = in_process(
            &rgit_cmd(root, &["cat-file", "--batch"]),
            exact_input.as_bytes(),
        )?;
        assert!(actual_batch.status.success());
        assert_eq!(actual_batch.stdout, expected_batch, "{hash_name}: --batch");
    }
    Ok(())
}

/// PWR-1241: `count-objects -v` / `-vH` CLI parity across multi-pack + MIDX +
/// loose/prune-packable objects with zero pack reads or verifies.
#[test]
fn count_objects_verbose_cli_parity_and_work_budgets() -> Result {
    for hash_name in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        for p in 0..3usize {
            let mut stream = Vec::new();
            let ts = 1_700_400_000 + p * 100;
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(stream, "committer W20 <w20@example.invalid> {ts} +0000")?;
            writeln!(stream, "data 5\npk{p}\n\n")?;
            if p > 0 {
                writeln!(stream, "from refs/heads/main^0")?;
            }
            for j in 0..40usize {
                let body = format!("pack-{p}-blob-{j}-{hash_name}\n");
                writeln!(stream, "M 100644 inline p{p}/f{j:02}.txt")?;
                writeln!(stream, "data {}", body.len())?;
                stream.extend_from_slice(body.as_bytes());
                stream.push(b'\n');
            }
            writeln!(stream, "done")?;
            git_stdin(root, &["fast-import", "--quiet"], &stream)?;
            git(root, &["repack", "-d", "-q"])?;
        }
        git(root, &["multi-pack-index", "write"])?;

        // Zero loose objects: exact CLI parity + zero pack reads.
        reset_hotpath_counters();
        reset_odb_perf_counters();
        same(root, &["count-objects", "-v"])?;
        same(root, &["count-objects", "-vH"])?;
        let hot = hotpath_counters();
        let odb = odb_perf_counters();
        assert_eq!(
            hot.pack_record_reads + hot.pack_verifies,
            0,
            "{hash_name}: {hot:?}"
        );
        assert_eq!(
            odb.pack_file_reads + odb.pack_window_fills,
            0,
            "{hash_name}: {odb:?}"
        );

        // Add unique + duplicate loose objects and verify exact CLI parity again.
        git_stdin(
            root,
            &["hash-object", "-w", "--stdin"],
            b"unique-loose-cli\n",
        )?;
        let dup = format!("pack-0-blob-0-{hash_name}\n");
        git_stdin(root, &["hash-object", "-w", "--stdin"], dup.as_bytes())?;
        same(root, &["count-objects", "-v"])?;
        same(root, &["count-objects", "-vH"])?;
    }
    Ok(())
}

/// PWR-1241: Short CLI commands (`show --stat HEAD`, `rev-list -n 10 HEAD`,
/// `log -n 10 --oneline`, `cat-file -t HEAD`) on a ~2.5 MiB pack must never
/// eagerly read the whole pack into RAM.
#[test]
fn medium_pack_cli_short_commands_avoid_whole_pack_read() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut stream = Vec::new();
    for i in 0..100usize {
        let ts = 1_700_500_000 + i * 60;
        let msg = format!("commit {i:03}\n");
        writeln!(stream, "commit refs/heads/main")?;
        writeln!(stream, "committer W20 <w20@example.invalid> {ts} +0000")?;
        writeln!(stream, "data {}\n{msg}", msg.len())?;
        let blob = deterministic_blob(9000 + i as u64, 24 * 1024);
        writeln!(stream, "M 100644 inline data/b{i:03}.bin")?;
        writeln!(stream, "data {}", blob.len())?;
        stream.extend_from_slice(&blob);
        stream.push(b'\n');
    }
    writeln!(stream, "done")?;
    git_stdin(root, &["fast-import", "--quiet"], &stream)?;
    git(root, &["repack", "-ad", "-q"])?;

    let mut pack_len = 0u64;
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let p = entry?.path();
        if p.extension().and_then(|s| s.to_str()) == Some("pack") {
            pack_len = fs::metadata(&p)?.len();
        }
    }
    assert!(
        pack_len > 2 * 1024 * 1024 && pack_len < 8 * 1024 * 1024,
        "expected 2..8 MiB pack, got {pack_len}"
    );

    for args in [
        &["rev-list", "-n", "10", "HEAD"][..],
        &["log", "-n", "10", "--oneline"][..],
        &["show", "--stat", "HEAD"][..],
        &["cat-file", "-t", "HEAD"][..],
    ] {
        reset_odb_perf_counters();
        same(root, args)?;
        let odb = odb_perf_counters();
        assert!(
            (odb.pack_window_bytes as u64) < pack_len / 4,
            "{args:?} eagerly read too many pack bytes ({} / {pack_len}): {odb:?}",
            odb.pack_window_bytes
        );
    }
    Ok(())
}
