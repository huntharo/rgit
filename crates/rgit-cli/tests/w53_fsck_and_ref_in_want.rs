//! PWR-992 (`[W53-2]`): Incoming object fsck (`fetch.fsckObjects` /
//! `transfer.fsckObjects` / `fetch.fsck.<msg-id>`) in fetch/pull/clone
//! quarantine and Protocol v2 `ref-in-want` (`uploadpack.allowRefInWant`,
//! `uploadpack.hideRefs` / `transfer.hideRefs`, closing `t5703`).
#![forbid(unsafe_code)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use crate::support::{self, Result, git, git_command, rgit, rgit_subprocess};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "non-UTF-8 test fixture path".into())
}

fn init_repo(root: &Path, hash: &str, backend: &str, bare: bool) -> Result<bool> {
    fs::create_dir_all(root)?;
    let mut cmd = git_command(root);
    cmd.args([
        "init",
        "-q",
        "-b",
        "main",
        &format!("--object-format={hash}"),
    ]);
    if backend != "files" {
        cmd.arg(format!("--ref-format={backend}"));
    }
    if bare {
        cmd.arg("--bare");
    }
    let out = cmd.output()?;
    if out.status.success() {
        if !bare {
            git(root, &["config", "user.name", "Test"])?;
            git(root, &["config", "user.email", "test@example.invalid"])?;
            git(root, &["config", "gc.auto", "0"])?;
        }
        Ok(true)
    } else if backend == "reftable"
        && String::from_utf8_lossy(&out.stderr).contains("unknown option")
    {
        eprintln!("SKIP: C Git lacks reftable on this host");
        Ok(false)
    } else {
        Err(format!("git init failed: {}", String::from_utf8_lossy(&out.stderr)).into())
    }
}

fn commit_file(root: &Path, path: &str, contents: &[u8], msg: &str) -> Result<String> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(full, contents)?;
    git(root, &["add", "--", path])?;
    git(root, &["commit", "-q", "-m", msg])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn hash_literal(root: &Path, kind: &str, payload: &[u8]) -> Result<String> {
    let mut child = git_command(root)
        .args(["hash-object", "--literally", "-t", kind, "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(payload)?;
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn pack_files(git_dir: &Path) -> Result<Vec<String>> {
    let pack = git_dir.join("objects/pack");
    if !pack.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(pack)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

fn has_quarantine_dirs(git_dir: &Path) -> Result<bool> {
    let objects = git_dir.join("objects");
    if !objects.exists() {
        return Ok(false);
    }
    for entry in fs::read_dir(objects)? {
        if entry?
            .file_name()
            .to_string_lossy()
            .starts_with(".rgit-quarantine-")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn show_refs(root: &Path) -> Result<String> {
    let out = git_command(root)
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .output()?;
    Ok(String::from_utf8(out.stdout)?)
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(hex.len() / 2);
    for chunk in hex.as_bytes().as_chunks::<2>().0 {
        out.push(u8::from_str_radix(std::str::from_utf8(chunk)?, 16)?);
    }
    Ok(out)
}

#[cfg(unix)]
fn ssh_shim(root: &Path, server_bin: Option<&str>) -> Result<PathBuf> {
    let path = root.join(if server_bin.is_some() {
        "ssh-rgit-shim"
    } else {
        "ssh-git-shim"
    });
    let script = match server_bin {
        Some(bin) => format!(
            "#!/bin/sh\nfor last do :; done\nsuffix=${{last#* }}\neval \"set -- $suffix\"\nexec '{bin}' upload-pack \"$@\"\n"
        ),
        None => "#!/bin/sh\nfor last do :; done\nexec /bin/sh -c \"$last\"\n".to_owned(),
    };
    support::write_executable(&path, &script)?;
    Ok(path)
}

fn rgit_with_ssh(cwd: &Path, ssh: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(RGIT);
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", cwd.join("absent-global"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_SSH_VARIANT")
        .env("RGIT_SSH", ssh)
        .args(args);
    Ok(cmd.output()?)
}

fn pkt(line: &str) -> Vec<u8> {
    format!("{:04x}{line}", line.len() + 4).into_bytes()
}

fn run_upload_pack(
    root: &Path,
    ours: bool,
    extra_cfg: &[&str],
    args: &[&str],
    input: &[u8],
) -> Result<Output> {
    let mut cmd = if ours {
        let mut c = Command::new(RGIT);
        c.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("absent-global"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS");
        c
    } else {
        git_command(root)
    };
    for pair in extra_cfg {
        cmd.args(["-c", pair]);
    }
    cmd.env("GIT_PROTOCOL", "version=2")
        .arg("upload-pack")
        .args(args)
        .arg(".");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _ = child.stdin.take().ok_or("stdin")?.write_all(input);
    Ok(child.wait_with_output()?)
}

/// Build an adversarial source repo whose `refs/heads/case_<name>` branches
/// each hold a distinct malformed or edge-case object.
fn build_adversarial_source(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    if !init_repo(root, hash, backend, false)? {
        return Ok(false);
    }
    let ok_commit = commit_file(root, "good.txt", b"hello\n", "good commit")?;
    let ok_tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?
        .trim()
        .to_owned();
    let ok_blob_bytes = hex_to_bytes(
        String::from_utf8(git(root, &["rev-parse", "HEAD:good.txt"])?.stdout)?.trim(),
    )?;

    // 1. Bad author email
    let bad_email = hash_literal(
        root,
        "commit",
        format!(
            "tree {ok_tree}\nauthor Missing 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nbad email\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/bad_email", &bad_email])?;

    // 2. Bad author timestamp (negative)
    let bad_date = hash_literal(
        root,
        "commit",
        format!(
            "tree {ok_tree}\nauthor A <a@b.c> -42 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nbad date\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/bad_date", &bad_date])?;

    // 3. Bad author timezone
    let bad_tz = hash_literal(
        root,
        "commit",
        format!(
            "tree {ok_tree}\nauthor A <a@b.c> 1700000000 +000\ncommitter A <a@b.c> 1700000000 +0000\n\nbad tz\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/bad_tz", &bad_tz])?;

    // 4. NUL in commit header
    let nul_hdr = hash_literal(
        root,
        "commit",
        format!(
            "tree {ok_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\nx\0y\n\nnul\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/nul_hdr", &nul_hdr])?;

    // 5. Unterminated header
    let unterm = hash_literal(
        root,
        "commit",
        format!(
            "tree {ok_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/unterm", &unterm])?;

    // 6. Zero-padded tree filemode
    let zp_tree = hash_literal(
        root,
        "tree",
        &[b"0100644 good.txt\0".as_slice(), &ok_blob_bytes].concat(),
    )?;
    let zp_commit = hash_literal(
        root,
        "commit",
        format!(
            "tree {zp_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nzp\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/zero_padded", &zp_commit])?;

    // 7. Unsorted tree
    let unsorted_tree = hash_literal(
        root,
        "tree",
        &[
            b"100644 b\0".as_slice(),
            &ok_blob_bytes,
            b"100644 a\0",
            &ok_blob_bytes,
        ]
        .concat(),
    )?;
    let unsorted_commit = hash_literal(
        root,
        "commit",
        format!(
            "tree {unsorted_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nunsorted\n"
        )
        .as_bytes(),
    )?;
    git(
        root,
        &["update-ref", "refs/heads/unsorted", &unsorted_commit],
    )?;

    // 8. Duplicate tree entries
    let dup_tree = hash_literal(
        root,
        "tree",
        &[
            b"100644 a\0".as_slice(),
            &ok_blob_bytes,
            b"100644 a\0",
            &ok_blob_bytes,
        ]
        .concat(),
    )?;
    let dup_commit = hash_literal(
        root,
        "commit",
        format!(
            "tree {dup_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ndup\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/dup_tree", &dup_commit])?;

    // 9. .gitmodules symlink
    let gm_sym_tree = hash_literal(
        root,
        "tree",
        &[b"120000 .gitmodules\0".as_slice(), &ok_blob_bytes].concat(),
    )?;
    let gm_sym_commit = hash_literal(
        root,
        "commit",
        format!(
            "tree {gm_sym_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ngm sym\n"
        )
        .as_bytes(),
    )?;
    git(
        root,
        &["update-ref", "refs/heads/gm_symlink", &gm_sym_commit],
    )?;

    // 10. .gitmodules URL injection
    let gm_url_blob = hex_to_bytes(&hash_literal(
        root,
        "blob",
        b"[submodule \"s\"]\n\tpath = sub\n\turl = -u./evil\n",
    )?)?;
    let gm_url_tree = hash_literal(
        root,
        "tree",
        &[b"100644 .gitmodules\0".as_slice(), &gm_url_blob].concat(),
    )?;
    let gm_url_commit = hash_literal(
        root,
        "commit",
        format!(
            "tree {gm_url_tree}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ngm url\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/heads/gm_url", &gm_url_commit])?;

    // 11. Bad tagger timestamp
    let bad_tag = hash_literal(
        root,
        "tag",
        format!(
            "object {ok_commit}\ntype commit\ntag bad-tag\ntagger A <a@b.c> notanumber +0000\n\nbad tagger\n"
        )
        .as_bytes(),
    )?;
    git(root, &["update-ref", "refs/tags/bad_tag", &bad_tag])?;

    // 12. Valid warn-only tag (missing tagger) -> accepted by both C Git and rgit
    let warn_tag = hash_literal(
        root,
        "tag",
        format!("object {ok_commit}\ntype commit\ntag warn-tag\n\nno tagger\n").as_bytes(),
    )?;
    git(root, &["update-ref", "refs/tags/warn_tag", &warn_tag])?;

    Ok(true)
}

// upstream=t5504 upstream=t7450
#[test]
fn incoming_fsck_adversarial_corpus_matches_c_git_across_transports_hashes_and_backends() -> Result
{
    let corpus = [
        ("refs/heads/main", true, ""),
        ("refs/tags/warn_tag", true, ""),
        ("refs/heads/bad_email", false, "missingEmail"),
        ("refs/heads/bad_date", false, "badDate"),
        ("refs/heads/bad_tz", false, "badTimezone"),
        ("refs/heads/nul_hdr", false, "nulInHeader"),
        ("refs/heads/unterm", false, "unterminatedHeader"),
        ("refs/heads/zero_padded", false, ""),
        ("refs/heads/unsorted", false, ""),
        ("refs/heads/dup_tree", false, ""),
        ("refs/heads/gm_symlink", false, "gitmodulesSymlink"),
        ("refs/heads/gm_url", false, "gitmodulesUrl"),
        ("refs/tags/bad_tag", false, "badDate"),
    ];

    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let root = tempfile::tempdir()?;
            let src = root.path().join("src");
            if !build_adversarial_source(&src, hash, backend)? {
                continue;
            }
            // Local transport differential parity across full adversarial corpus.
            for &(refname, expect_ok, msg_id) in &corpus {
                let git_dst = root.path().join(format!("g_{}", refname.replace('/', "_")));
                let rgit_dst = root.path().join(format!("r_{}", refname.replace('/', "_")));
                init_repo(&git_dst, hash, backend, false)?;
                init_repo(&rgit_dst, hash, backend, false)?;
                let before_packs = pack_files(&rgit_dst.join(".git"))?;
                let before_refs = show_refs(&rgit_dst)?;
                let spec = format!("{refname}:refs/remotes/o/target");
                let g_out = git_command(&git_dst)
                    .args([
                        "-c",
                        "transfer.fsckObjects=true",
                        "fetch",
                        "--no-tags",
                        path_str(&src)?,
                        &spec,
                    ])
                    .output()?;
                let r_out = rgit(
                    &rgit_dst,
                    &[
                        "-c",
                        "transfer.fsckObjects=true",
                        "fetch",
                        "--no-tags",
                        path_str(&src)?,
                        &spec,
                    ],
                )?;
                assert_eq!(
                    g_out.status.success(),
                    expect_ok,
                    "{hash}/{backend}/{refname}: git={g_out:?}"
                );
                assert_eq!(
                    r_out.status.success(),
                    expect_ok,
                    "{hash}/{backend}/{refname}: rgit={r_out:?}"
                );
                if expect_ok {
                    assert_eq!(show_refs(&rgit_dst)?, show_refs(&git_dst)?);
                } else {
                    if !msg_id.is_empty() {
                        assert!(
                            String::from_utf8_lossy(&r_out.stderr).contains(msg_id),
                            "{hash}/{backend}/{refname}: expected {msg_id} in {r_out:?}"
                        );
                    }
                    assert_eq!(
                        pack_files(&rgit_dst.join(".git"))?,
                        before_packs,
                        "{hash}/{backend}/{refname}: pack leaked on fsck rejection"
                    );
                    assert_eq!(
                        show_refs(&rgit_dst)?,
                        before_refs,
                        "{hash}/{backend}/{refname}: ref leaked on fsck rejection"
                    );
                    assert!(!rgit_dst.join(".git/FETCH_HEAD").exists());
                    assert!(!has_quarantine_dirs(&rgit_dst.join(".git"))?);
                }
            }

            // Config precedence: fetch.fsck.<msg-id>=ignore admits bad_email,
            // while fsck.missingEmail=ignore does NOT override fetch.fsckObjects=true.
            let prec_dir = root.path().join("precedence");
            init_repo(&prec_dir, hash, backend, false)?;
            let still_rejected = rgit(
                &prec_dir,
                &[
                    "-c",
                    "fetch.fsckObjects=true",
                    "-c",
                    "fsck.missingEmail=ignore",
                    "fetch",
                    "--no-tags",
                    path_str(&src)?,
                    "refs/heads/bad_email:refs/remotes/o/be",
                ],
            )?;
            assert!(!still_rejected.status.success());
            assert!(show_refs(&prec_dir)?.is_empty());
            let admitted = rgit(
                &prec_dir,
                &[
                    "-c",
                    "fetch.fsckObjects=true",
                    "-c",
                    "fetch.fsck.missingEmail=ignore",
                    "fetch",
                    "--no-tags",
                    path_str(&src)?,
                    "refs/heads/bad_email:refs/remotes/o/be",
                ],
            )?;
            assert!(
                admitted.status.success(),
                "{}",
                String::from_utf8_lossy(&admitted.stderr)
            );

            // Clean clone and pull succeed with transfer.fsckObjects=true, while
            // pulling a bad branch fails closed with zero published packs/refs.
            let clean_src = root.path().join("clean_src");
            init_repo(&clean_src, hash, backend, false)?;
            let c1 = commit_file(&clean_src, "a.txt", b"v1\n", "v1")?;
            let cloned = root.path().join("cloned");
            let clone_out = rgit(
                root.path(),
                &[
                    "-c",
                    "transfer.fsckObjects=true",
                    "clone",
                    "-c",
                    "fetch.fsckObjects=true",
                    path_str(&clean_src)?,
                    path_str(&cloned)?,
                ],
            )?;
            assert!(
                clone_out.status.success(),
                "{}",
                String::from_utf8_lossy(&clone_out.stderr)
            );
            assert_eq!(
                String::from_utf8(git(&cloned, &["rev-parse", "HEAD"])?.stdout)?.trim(),
                c1
            );
            // Advance clean_src with a malformed commit and verify `pull` fails closed.
            let bad_pull = hash_literal(
                &clean_src,
                "commit",
                format!(
                    "tree {}\nparent {c1}\nauthor Missing 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nbad\n",
                    String::from_utf8(git(&clean_src, &["rev-parse", "HEAD^{tree}"])?.stdout)?.trim()
                )
                .as_bytes(),
            )?;
            git(&clean_src, &["update-ref", "refs/heads/main", &bad_pull])?;
            let before_pull_packs = pack_files(&cloned.join(".git"))?;
            let before_pull_refs = show_refs(&cloned)?;
            let pull_out = rgit(&cloned, &["pull", "--ff-only", "origin", "main"])?;
            assert!(!pull_out.status.success());
            assert!(
                String::from_utf8_lossy(&pull_out.stderr).contains("missingEmail"),
                "{pull_out:?}"
            );
            assert_eq!(pack_files(&cloned.join(".git"))?, before_pull_packs);
            assert_eq!(show_refs(&cloned)?, before_pull_refs);

            // Packed single-pack local source containing BOTH clean `main` and unrelated
            // malformed `bad_email`: fetching clean `main` with `fetch.fsckObjects=true`
            // must pack only the requested closure instead of failing via single-pack copy!
            git(&src, &["repack", "-a", "-d", "-q"])?;
            let packed_dst = root.path().join("packed_clean_dst");
            init_repo(&packed_dst, hash, backend, false)?;
            let packed_fetch = rgit(
                &packed_dst,
                &[
                    "-c",
                    "fetch.fsckObjects=true",
                    "fetch",
                    "--no-tags",
                    path_str(&src)?,
                    "refs/heads/main:refs/remotes/origin/main",
                ],
            )?;
            assert!(
                packed_fetch.status.success(),
                "{hash}/{backend} packed clean fetch failed: {packed_fetch:?}"
            );
            assert_eq!(
                git(&packed_dst, &["rev-parse", "refs/remotes/origin/main"])?.stdout,
                git(&src, &["rev-parse", "refs/heads/main"])?.stdout
            );
        }
    }

    // Smart HTTP and SSH differential parity against C Git upload-pack!
    let net_root = tempfile::tempdir()?;
    let http_bare = net_root.path().join("server.git");
    init_repo(&http_bare, "sha1", "files", true)?;
    let work = net_root.path().join("work");
    build_adversarial_source(&work, "sha1", "files")?;
    git(
        &work,
        &[
            "push",
            "-q",
            path_str(&http_bare)?,
            "refs/heads/main",
            "refs/heads/bad_email",
            "refs/heads/zero_padded",
            "refs/heads/gm_url",
            "refs/tags/bad_tag",
        ],
    )?;
    let server = crate::transport_http::Server::start(net_root.path(), None, false)?;
    for (refname, expect_ok, expected_msg) in [
        ("refs/heads/main", true, ""),
        ("refs/heads/bad_email", false, "missingEmail"),
        ("refs/heads/zero_padded", false, ""),
        ("refs/heads/gm_url", false, "gitmodulesUrl"),
        ("refs/tags/bad_tag", false, "badDate"),
    ] {
        let g_client = net_root
            .path()
            .join(format!("http_g_{}", refname.replace('/', "_")));
        let r_client = net_root
            .path()
            .join(format!("http_r_{}", refname.replace('/', "_")));
        init_repo(&g_client, "sha1", "files", false)?;
        init_repo(&r_client, "sha1", "files", false)?;
        let spec = format!("{refname}:refs/remotes/o/t");
        let g_out = git_command(&g_client)
            .args([
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--no-tags",
                &server.url,
                &spec,
            ])
            .output()?;
        let r_out = rgit_subprocess(
            &r_client,
            &[
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--no-tags",
                &server.url,
                &spec,
            ],
        )?;
        assert_eq!(
            g_out.status.success(),
            expect_ok,
            "HTTP git {refname}: {g_out:?}"
        );
        assert_eq!(
            r_out.status.success(),
            expect_ok,
            "HTTP rgit {refname}: {r_out:?}"
        );
        if !expect_ok {
            assert!(
                String::from_utf8_lossy(&r_out.stderr).contains(expected_msg),
                "HTTP rgit {refname}: {r_out:?}"
            );
            assert!(pack_files(&r_client.join(".git"))?.is_empty());
            assert!(show_refs(&r_client)?.is_empty());
        }
    }
    // Verify fetch.fsck.zeroPaddedFilemode=ignore over Smart HTTP matches C Git!
    let zp_ok = net_root.path().join("http_zp_ignore");
    init_repo(&zp_ok, "sha1", "files", false)?;
    let r_zp = rgit_subprocess(
        &zp_ok,
        &[
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "fetch.fsck.zeroPaddedFilemode=ignore",
            "fetch",
            "--no-tags",
            &server.url,
            "refs/heads/zero_padded:refs/remotes/o/zp",
        ],
    )?;
    assert!(
        r_zp.status.success(),
        "HTTP zeroPadded ignore: {}",
        String::from_utf8_lossy(&r_zp.stderr)
    );
    server.finish();

    #[cfg(unix)]
    {
        let ssh = ssh_shim(net_root.path(), None)?;
        let ssh_url = format!("ssh://localhost{}", http_bare.display());
        for (refname, expect_ok, expected_msg) in [
            ("refs/heads/main", true, ""),
            ("refs/heads/bad_email", false, "missingEmail"),
            ("refs/heads/gm_url", false, "gitmodulesUrl"),
        ] {
            let r_client = net_root
                .path()
                .join(format!("ssh_r_{}", refname.replace('/', "_")));
            init_repo(&r_client, "sha1", "files", false)?;
            let spec = format!("{refname}:refs/remotes/o/t");
            let out = rgit_with_ssh(
                &r_client,
                &ssh,
                &[
                    "-c",
                    "transfer.fsckObjects=true",
                    "fetch",
                    "--no-tags",
                    &ssh_url,
                    &spec,
                ],
            )?;
            assert_eq!(out.status.success(), expect_ok, "SSH {refname}: {out:?}");
            if !expect_ok {
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains(expected_msg),
                    "SSH {refname}: {out:?}"
                );
                assert!(pack_files(&r_client.join(".git"))?.is_empty());
                assert!(show_refs(&r_client)?.is_empty());
            }
        }
    }
    Ok(())
}

#[test]
fn incoming_fsck_failpoint_crashes_leave_zero_published_packs_or_refs() -> Result {
    let root = tempfile::tempdir()?;
    let src = root.path().join("src");
    init_repo(&src, "sha1", "files", false)?;
    commit_file(
        &src,
        ".gitmodules",
        b"[submodule \"ok\"]\n\tpath = sub\n\turl = https://example.invalid/sub.git\n",
        "valid submodule",
    )?;
    let dst = root.path().join("dst");
    init_repo(&dst, "sha1", "files", false)?;
    git(&dst, &["remote", "add", "origin", path_str(&src)?])?;
    git(&dst, &["config", "fetch.fsckObjects", "true"])?;

    #[cfg(feature = "failpoints")]
    {
        let idx_files = |git_dir: &Path| -> Result<Vec<String>> {
            let dir = git_dir.join("objects/pack");
            if !dir.exists() {
                return Ok(Vec::new());
            }
            let mut names = Vec::new();
            for entry in fs::read_dir(dir)? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if name.ends_with(".idx") {
                    names.push(name);
                }
            }
            names.sort();
            Ok(names)
        };
        for (point, expect_pack, expect_idx) in [
            ("transport.fsck-before-stage:error", false, false),
            ("transport.fsck-before-stage:abort", false, false),
            ("transport.pack-validated:error", false, false),
            ("transport.pack-before-index:error", false, false),
            ("transport.pack-before-index:abort", true, false),
            ("transport.fetch-before-refs:error", true, true),
        ] {
            let case_dst = root
                .path()
                .join(format!("fp_{}", point.replace(['.', ':'], "_")));
            init_repo(&case_dst, "sha1", "files", false)?;
            git(&case_dst, &["remote", "add", "origin", path_str(&src)?])?;
            git(&case_dst, &["config", "fetch.fsckObjects", "true"])?;
            let out = Command::new(RGIT)
                .current_dir(&case_dst)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", case_dst.join("absent-global"))
                .env("RGIT_FAILPOINT", point)
                .args(["fetch", "origin"])
                .output()?;
            assert!(!out.status.success(), "{point}: {out:?}");
            assert!(
                show_refs(&case_dst)?.is_empty(),
                "{point}: refs published despite failpoint"
            );
            assert!(!case_dst.join(".git/FETCH_HEAD").exists());
            if !expect_pack {
                assert!(
                    pack_files(&case_dst.join(".git"))?.is_empty(),
                    "{point}: pack published before stage/index"
                );
            }
            if !expect_idx {
                assert!(
                    idx_files(&case_dst.join(".git"))?.is_empty(),
                    "{point}: pack index published despite failpoint"
                );
            }
            // For hard aborts after pack staging, stale *.lock files remain (ADR-0003:
            // never automatically delete another writer's lock). Verify retry refuses while
            // stale locks exist, then converges cleanly once stale locks are cleared.
            if point == "transport.pack-before-index:abort" {
                let locked = rgit_subprocess(&case_dst, &["fetch", "origin"])?;
                assert!(
                    !locked.status.success(),
                    "{point}: retry must not steal stale lock"
                );
                let mut stack = vec![case_dst.join(".git")];
                while let Some(dir) = stack.pop() {
                    for entry in fs::read_dir(&dir)? {
                        let path = entry?.path();
                        if path.is_dir() {
                            stack.push(path);
                        } else if path.extension().and_then(|s| s.to_str()) == Some("lock") {
                            fs::remove_file(path)?;
                        }
                    }
                }
            }
            // Retry without failpoint converges cleanly and passes git fsck --strict.
            let retry = rgit_subprocess(&case_dst, &["fetch", "origin"])?;
            assert!(retry.status.success(), "{point} retry: {retry:?}");
            git(&case_dst, &["fsck", "--full", "--strict"])?;
        }
        // Clone abort at fsck-before-stage leaves zero destination directory.
        let clone_target = root.path().join("fp_clone");
        let out = Command::new(RGIT)
            .current_dir(root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.path().join("absent-global"))
            .env("RGIT_FAILPOINT", "transport.fsck-before-stage:abort")
            .args([
                "-c",
                "transfer.fsckObjects=true",
                "clone",
                path_str(&src)?,
                path_str(&clone_target)?,
            ])
            .output()?;
        assert!(!out.status.success());
        assert!(!clone_target.exists());
    }

    // Even without failpoints feature, a clean fetch with fetch.fsckObjects=true
    // converges and passes strict C Git fsck.
    let ok = rgit_subprocess(&dst, &["fetch", "origin"])?;
    assert!(ok.status.success(), "{ok:?}");
    git(&dst, &["fsck", "--full", "--strict"])?;
    Ok(())
}

// upstream=t5703
#[test]
fn protocol_v2_ref_in_want_and_hide_refs_differential_oracle() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let root = tempfile::tempdir()?;
            let srv = root.path().join("srv");
            if !init_repo(&srv, hash, backend, false)? {
                continue;
            }
            commit_file(&srv, "f.txt", b"v1\n", "c1")?;
            git(&srv, &["checkout", "-q", "-b", "priv/secret"])?;
            commit_file(&srv, "s.txt", b"secret\n", "c2")?;
            git(&srv, &["checkout", "-q", "-b", "priv/public"])?;
            commit_file(&srv, "p.txt", b"public\n", "c3")?;
            git(&srv, &["checkout", "-q", "main"])?;
            git(&srv, &["tag", "-a", "-m", "v1", "v1"])?;
            git(
                &srv,
                &["config", "--add", "transfer.hideRefs", "refs/heads/priv"],
            )?;
            git(&srv, &["config", "uploadpack.allowRefInWant", "true"])?;
            git(
                &srv,
                &[
                    "config",
                    "--add",
                    "uploadpack.hideRefs",
                    "!refs/heads/priv/public",
                ],
            )?;

            // 1. Capability advertisement includes ref-in-want.
            let ad_r = run_upload_pack(
                &srv,
                true,
                &[],
                &["--stateless-rpc", "--advertise-refs"],
                b"",
            )?;
            assert!(ad_r.status.success());
            let ad_text = String::from_utf8(ad_r.stdout)?;
            assert!(ad_text.contains("ref-in-want"), "{ad_text}");

            // 2. ls-refs omits priv/secret and exposes priv/public — byte-identical to C Git!
            let ls_req = [
                pkt("command=ls-refs\n"),
                pkt(&format!("object-format={hash}\n")),
                b"0001".to_vec(),
                pkt("symrefs\n"),
                pkt("peel\n"),
                b"0000".to_vec(),
            ]
            .concat();
            let ls_g = run_upload_pack(&srv, false, &[], &["--stateless-rpc"], &ls_req)?;
            let ls_r = run_upload_pack(&srv, true, &[], &["--stateless-rpc"], &ls_req)?;
            assert!(ls_g.status.success() && ls_r.status.success());
            assert_eq!(
                ls_r.stdout, ls_g.stdout,
                "{hash}/{backend} ls-refs mismatch"
            );
            let ls_text = String::from_utf8_lossy(&ls_r.stdout);
            assert!(
                ls_text.contains("refs/heads/priv/public")
                    && !ls_text.contains("refs/heads/priv/secret"),
                "expected priv/public visible and priv/secret hidden: {ls_text}"
            );
            // Trailing-slash hideRefs rule matches C Git byte-for-byte.
            let ls_slash_g = run_upload_pack(
                &srv,
                false,
                &["transfer.hideRefs=refs/heads/priv/public/"],
                &["--stateless-rpc"],
                &ls_req,
            )?;
            let ls_slash_r = run_upload_pack(
                &srv,
                true,
                &["transfer.hideRefs=refs/heads/priv/public/"],
                &["--stateless-rpc"],
                &ls_req,
            )?;
            assert!(ls_slash_g.status.success() && ls_slash_r.status.success());
            assert_eq!(
                ls_slash_r.stdout, ls_slash_g.stdout,
                "{hash}/{backend} trailing-slash hideRefs mismatch"
            );

            // 3. Valid want-ref (including unhidden priv/public and tag) matches C Git wanted-refs!
            let valid_req = [
                pkt("command=fetch\n"),
                pkt(&format!("object-format={hash}\n")),
                b"0001".to_vec(),
                pkt("no-progress\n"),
                pkt("want-ref refs/tags/v1\n"),
                pkt("want-ref refs/heads/priv/public\n"),
                pkt("want-ref HEAD\n"),
                pkt("done\n"),
                b"0000".to_vec(),
            ]
            .concat();
            let fg = run_upload_pack(&srv, false, &[], &["--stateless-rpc"], &valid_req)?;
            let fr = run_upload_pack(&srv, true, &[], &["--stateless-rpc"], &valid_req)?;
            assert!(fg.status.success(), "{hash}/{backend} git: {fg:?}");
            assert!(fr.status.success(), "{hash}/{backend} rgit: {fr:?}");
            let pack_end = fg
                .stdout
                .windows(9)
                .position(|w| w == b"packfile\n")
                .ok_or("missing packfile")?
                + 9;
            assert_eq!(
                fr.stdout.get(..pack_end),
                Some(&fg.stdout[..pack_end]),
                "{hash}/{backend} wanted-refs header mismatch"
            );

            // 4. Hidden, missing, duplicate, and invalid refnames fail cleanly before wanted-refs/packfile.
            for bad_name in [
                "refs/heads/priv/secret",
                "refs/heads/nonexistent",
                "../evil",
                "refs/heads/a..b",
            ] {
                let bad_req = [
                    pkt("command=fetch\n"),
                    pkt(&format!("object-format={hash}\n")),
                    b"0001".to_vec(),
                    pkt(&format!("want-ref {bad_name}\n")),
                    pkt("done\n"),
                    b"0000".to_vec(),
                ]
                .concat();
                let bg = run_upload_pack(&srv, false, &[], &["--stateless-rpc"], &bad_req)?;
                let br = run_upload_pack(&srv, true, &[], &["--stateless-rpc"], &bad_req)?;
                assert!(!bg.status.success(), "git admitted {bad_name}");
                assert!(!br.status.success(), "rgit admitted {bad_name}");
                let out_text = String::from_utf8_lossy(&br.stdout);
                assert!(
                    out_text.contains("ERR unknown ref"),
                    "{bad_name}: {out_text}"
                );
                assert!(!out_text.contains("wanted-refs") && !out_text.contains("packfile"));
            }

            // 5. CLI `-c uploadpack.hideRefs=...` override works on `rgit upload-pack`.
            let cli_hide_req = [
                pkt("command=fetch\n"),
                pkt(&format!("object-format={hash}\n")),
                b"0001".to_vec(),
                pkt("want-ref refs/heads/priv/public\n"),
                pkt("done\n"),
                b"0000".to_vec(),
            ]
            .concat();
            let hidden_by_cli = run_upload_pack(
                &srv,
                true,
                &["uploadpack.hideRefs=refs/heads/priv/public"],
                &["--stateless-rpc"],
                &cli_hide_req,
            )?;
            assert!(!hidden_by_cli.status.success());
            assert!(String::from_utf8_lossy(&hidden_by_cli.stdout).contains("ERR unknown ref"));

            // 6. End-to-end interoperability: git <-> rgit upload-pack AND rgit <-> git upload-pack!
            #[cfg(unix)]
            {
                let git_client = root.path().join("git_from_rgit");
                init_repo(&git_client, hash, backend, false)?;
                let up_cmd = format!("--upload-pack='{RGIT}' upload-pack");
                let fetch_git = git_command(&git_client)
                    .env("GIT_TRACE_PACKET", "1")
                    .args([
                        "-c",
                        "protocol.version=2",
                        "fetch",
                        &up_cmd,
                        path_str(&srv)?,
                        "refs/heads/priv/public:refs/heads/got_pub",
                    ])
                    .output()?;
                let trace = String::from_utf8_lossy(&fetch_git.stderr);
                assert!(
                    fetch_git.status.success()
                        && trace.contains("want-ref refs/heads/priv/public")
                        && trace.contains("wanted-refs"),
                    "{hash}/{backend}: {trace}"
                );
                assert_eq!(
                    git(&git_client, &["rev-parse", "got_pub"])?.stdout,
                    git(&srv, &["rev-parse", "refs/heads/priv/public"])?.stdout
                );

                // Attempting to fetch hidden ref fails cleanly.
                let fetch_hidden = git_command(&git_client)
                    .args([
                        "-c",
                        "protocol.version=2",
                        "fetch",
                        &up_cmd,
                        path_str(&srv)?,
                        "refs/heads/priv/secret:refs/heads/got_sec",
                    ])
                    .output()?;
                assert!(!fetch_hidden.status.success());

                // rgit client over SSH fetching from C Git AND rgit upload-pack with ref-in-want + hideRefs.
                for (label, bin) in [("git", None), ("rgit", Some(RGIT))] {
                    let ssh = ssh_shim(root.path(), bin)?;
                    let ssh_url = format!("ssh://localhost{}", srv.display());
                    let rgit_client = root.path().join(format!("rgit_from_{label}"));
                    init_repo(&rgit_client, hash, backend, false)?;
                    let fetch_rgit = rgit_with_ssh(
                        &rgit_client,
                        &ssh,
                        &[
                            "-c",
                            "transfer.fsckObjects=true",
                            "fetch",
                            &ssh_url,
                            "refs/heads/priv/public:refs/heads/got_pub",
                        ],
                    )?;
                    assert!(
                        fetch_rgit.status.success(),
                        "{hash}/{backend}/{label}: {}",
                        String::from_utf8_lossy(&fetch_rgit.stderr)
                    );
                    assert_eq!(
                        git(&rgit_client, &["rev-parse", "got_pub"])?.stdout,
                        git(&srv, &["rev-parse", "refs/heads/priv/public"])?.stdout
                    );
                    let fetch_hidden_rgit = rgit_with_ssh(
                        &rgit_client,
                        &ssh,
                        &[
                            "fetch",
                            &ssh_url,
                            "refs/heads/priv/secret:refs/heads/got_sec",
                        ],
                    )?;
                    assert!(!fetch_hidden_rgit.status.success());
                }
            }
        }
    }
    Ok(())
}
