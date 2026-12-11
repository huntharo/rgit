//! Build fixtures with C Git and compare independently observed CLI output and ref state.

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use support::{Result, git, git_command};

const EARLY: &str = "1700000000";
const MIDDLE: &str = "1700000020";
const LATE: &str = "1700000040";
const EXPIRE: &[&str] = &[
    "reflog",
    "expire",
    "--expire=1700000015",
    "--expire-unreachable=never",
    "--rewrite",
    "--updateref",
    "main",
];

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = git_command(root).args(&args).output()?;
    if output.status.success() {
        Ok(true)
    } else if refs == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        eprintln!("SKIP: installed C Git lacks {hash}/{refs}");
        Ok(false)
    } else {
        Err(format!("git {args:?}: {output:?}").into())
    }
}

fn rgit(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS");
    command
}

fn timed<'a>(command: &'a mut Command, time: &str) -> &'a mut Command {
    command
        .env("GIT_AUTHOR_DATE", format!("{time} +0000"))
        .env("GIT_COMMITTER_DATE", format!("{time} +0000"))
}

fn success(output: Output, label: &[&str]) -> Output {
    assert!(
        output.status.success(),
        "{label:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let actual = success(rgit(root).args(args).output()?, args);
    let expected = git(root, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?}"
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn via_stdin(command: &mut Command, input: &[u8], args: &[&str]) -> Result<Vec<u8>> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing input pipe")?
        .write_all(input)?;
    Ok(success(child.wait_with_output()?, args).stdout)
}

fn compare_input(root: &Path, args: &[&str], input: &[u8]) -> Result {
    let expected = via_stdin(&mut git_command(root), input, args)?;
    let actual = via_stdin(&mut rgit(root), input, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{args:?}"
    );
    assert_eq!(actual, expected, "{args:?}");
    Ok(())
}

fn commit(root: &Path, time: &str, subject: &str, body: Option<&str>) -> Result {
    fs::write(root.join("tracked"), format!("{subject}\n"))?;
    git(root, &["add", "tracked"])?;
    let mut command = git_command(root);
    timed(&mut command, time).args(["commit", "-q", "-m", subject]);
    if let Some(body) = body {
        command.args(["-m", body]).env("GIT_AUTHOR_NAME", "Alias");
    }
    success(command.output()?, &["commit", subject]);
    Ok(())
}

fn tag(root: &Path, name: &str, time: &str) -> Result {
    success(
        timed(&mut git_command(root), time)
            .args(["tag", "-am", name, name])
            .output()?,
        &["tag", name],
    );
    Ok(())
}

fn history(root: &Path) -> Result {
    commit(root, EARLY, "root", None)?;
    tag(root, "old-tag", EARLY)?;
    tag(root, "new-tag", MIDDLE)?;
    git(root, &["tag", "light"])?;
    commit(
        root,
        MIDDLE,
        "second",
        Some(
            "Co-authored-by: Alias <test@example.invalid>\nCo-authored-by: Canonical <canonical@example.invalid>\nTopic: docs",
        ),
    )?;
    commit(
        root,
        LATE,
        "third",
        Some("Co-authored-by: Other <other@example.invalid>\nTopic: docs"),
    )?;
    Ok(())
}

#[test]
fn porcelain_and_metadata_match_c_git_across_repository_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            history(root)?;
            git(root, &["config", "core.abbrev", "9"])?;
            git(root, &["config", "core.editor", "my-editor"])?;
            git(root, &["config", "sequence.editor", "my-sequence-editor"])?;
            git(root, &["config", "core.pager", "my-pager"])?;
            git(root, &["config", "init.defaultBranch", "initial"])?;
            fs::write(root.join(".mailmap"), b"Repository <test@example.invalid>\n<same@example.invalid> <other@example.invalid>\n")?;
            fs::write(root.join("blob-map"), b"Blob <test@example.invalid>\n")?;
            let blob = String::from_utf8(git(root, &["hash-object", "-w", "blob-map"])?.stdout)?;
            git(root, &["config", "mailmap.blob", blob.trim()])?;
            fs::write(root.join("file-map"), b"Default <test@example.invalid>\nCanonical <canonical@example.invalid> aLiAs <TEST@example.invalid>\n")?;
            git(root, &["config", "mailmap.file", "file-map"])?;
            for args in [
                &["describe", "--tags", "HEAD", "HEAD~2"][..],
                &[
                    "describe",
                    "--all",
                    "--long",
                    "--abbrev=4",
                    "HEAD",
                    "HEAD~2",
                ],
                &[
                    "describe",
                    "--tags",
                    "--exclude",
                    "new-*",
                    "--match",
                    "*-tag",
                    "--first-parent",
                    "HEAD",
                ],
                &["describe", "--always", "--match", "missing"],
                &["describe", "--exact-match", "HEAD~2"],
                &["describe", "--dirty=+"],
                &["name-rev", "HEAD", "HEAD~", "HEAD~2", "old-tag", "light"],
                &[
                    "name-rev",
                    "--tags",
                    "--name-only",
                    "--always",
                    "--exclude=new-*",
                    "HEAD",
                    "HEAD~2",
                ],
                &["name-rev", "--refs=old-tag", "--name-only", "HEAD~2"],
                &["shortlog", "--summary", "--numbered", "--email", "HEAD"],
                &["shortlog", "--committer", "HEAD"],
                &[
                    "shortlog",
                    "-sne",
                    "--group=author",
                    "--group=trailer:co-authored-by",
                    "HEAD",
                ],
                &["shortlog", "-sn", "--group=trailer:Topic", "HEAD~", "HEAD"],
                &["shortlog", "-sne", "HEAD~2..HEAD"],
                &[
                    "check-mailmap",
                    "Alias <TEST@example.invalid>",
                    "<other@example.invalid>",
                    "<test@example.invalid>",
                ],
                &[
                    "log",
                    "-n",
                    "1",
                    "--format=%an|%ae|%aN|%aE|%cn|%cN",
                    "--no-mailmap",
                ],
                &["log", "-n", "1", "--no-mailmap"],
                &["log", "-n", "1", "--mailmap"],
                &["log", "--oneline", "--author=Canonical", "--mailmap"],
                &["log", "--oneline", "--author=Alias", "--no-mailmap"],
                &["log", "--oneline", "--committer=Default", "--mailmap"],
                &["blame", "--line-porcelain", "HEAD", "--", "tracked"],
            ] {
                compare(root, args)?;
            }
            compare_input(
                root,
                &["check-mailmap", "--stdin"],
                b"Alias <TEST@example.invalid>\n<other@example.invalid>\n",
            )?;
            let names = |bytes: Vec<u8>| -> Result<Vec<String>> {
                let mut lines = String::from_utf8(bytes)?
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                lines.sort_unstable();
                Ok(lines)
            };
            let args = &["name-rev", "--all"];
            assert_eq!(
                names(success(rgit(root).args(args).output()?, args).stdout)?,
                names(git(root, args)?.stdout)?,
            );
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD", "old-tag"])?.stdout)?;
            let input = format!(
                "IDs before {} end! {} after {}\n",
                id.lines().next().ok_or("HEAD")?,
                id.lines().nth(1).ok_or("tag")?,
                &id[..7]
            );
            compare_input(root, &["name-rev", "--stdin"], input.as_bytes())?;
            compare_input(
                root,
                &["name-rev", "--stdin", "--name-only"],
                input.as_bytes(),
            )?;
            fs::write(root.join("tracked"), b"dirty\n")?;
            compare(root, &["describe", "--dirty=+"])?;

            let input = b"subject\n\nBody\n\nSigned-off-by : First\nX-Key: old\n folded\n\n---\npatch text\n";
            for args in [
                &["interpret-trailers", "--parse"][..],
                &["interpret-trailers", "--only-input"],
                &[
                    "interpret-trailers",
                    "--where=before",
                    "--if-exists=replace",
                    "--trailer",
                    "X-Key=new",
                    "--where=end",
                    "--if-missing=doNothing",
                    "--trailer",
                    "No-Entry:no",
                ],
                &[
                    "interpret-trailers",
                    "--only-trailers",
                    "--unfold",
                    "--if-exists=add",
                    "--trailer",
                    "X-Key=new",
                ],
                &[
                    "interpret-trailers",
                    "--where=start",
                    "--trailer",
                    "Ack-by=Test",
                ],
            ] {
                compare_input(root, args, input)?;
            }
            for file in ["expected", "actual"] {
                fs::write(root.join(file), input)?;
            }
            git(
                root,
                &[
                    "interpret-trailers",
                    "--in-place",
                    "--trailer",
                    "Ack-by=Test",
                    "expected",
                ],
            )?;
            success(
                rgit(root)
                    .args([
                        "interpret-trailers",
                        "--in-place",
                        "--trailer",
                        "Ack-by=Test",
                        "actual",
                    ])
                    .output()?,
                &["interpret-trailers"],
            );
            assert_eq!(
                fs::read(root.join("actual"))?,
                fs::read(root.join("expected"))?
            );
            let variables = [
                "GIT_AUTHOR_IDENT",
                "GIT_COMMITTER_IDENT",
                "GIT_EDITOR",
                "GIT_PAGER",
                "GIT_DEFAULT_BRANCH",
                "GIT_SEQUENCE_EDITOR",
            ];
            let var_env = |cmd: &mut Command| {
                timed(cmd, MIDDLE)
                    .env("GIT_AUTHOR_NAME", "Person")
                    .env("GIT_AUTHOR_EMAIL", "person@example.invalid")
                    .env("GIT_COMMITTER_NAME", "Person")
                    .env("GIT_COMMITTER_EMAIL", "person@example.invalid")
                    .env_remove("GIT_EDITOR")
                    .env_remove("GIT_PAGER")
                    .env_remove("GIT_SEQUENCE_EDITOR");
            };
            for key in variables.into_iter().chain(["-l"]) {
                let mut native = rgit(root);
                let mut oracle = git_command(root);
                var_env(&mut native);
                var_env(&mut oracle);
                let actual = success(native.args(["var", key]).output()?, &["var", key]).stdout;
                let expected = success(oracle.args(["var", key]).output()?, &["var", key]).stdout;
                if key == "-l" {
                    let expected = String::from_utf8(expected)?;
                    let filtered = expected
                        .lines()
                        .filter(|line| {
                            line.split_once('=').is_none_or(|(key, _)| {
                                !key.starts_with("GIT_") || variables.contains(&key)
                            })
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert_eq!(String::from_utf8(actual)?, format!("{filtered}\n"));
                } else {
                    assert_eq!(actual, expected, "{key}");
                }
            }
        }
    }
    Ok(())
}

fn expiration_fixture(root: &Path) -> Result {
    commit(root, EARLY, "first", None)?;
    commit(root, MIDDLE, "second", None)?;
    commit(root, LATE, "third", None)?;
    success(
        timed(&mut git_command(root), EARLY)
            .args(["reset", "--hard", "HEAD~2"])
            .output()?,
        &["reset"],
    );
    Ok(())
}

fn log_view(root: &Path, name: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let tip = git(root, &["rev-parse", name])?.stdout;
    let log = git(root, &["reflog", "show", "--format=%H%x00%gs", name])?.stdout;
    Ok((tip, log))
}

#[test]
fn reflog_expire_matches_c_git_across_repository_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let native = tempfile::tempdir()?;
            let oracle = tempfile::tempdir()?;
            let (a, b) = (native.path(), oracle.path());
            if !init(a, hash, refs)? {
                continue;
            }
            assert!(init(b, hash, refs)?);
            for root in [a, b] {
                expiration_fixture(root)?;
            }
            let before = log_view(a, "main")?;
            assert_eq!(before, log_view(b, "main")?);
            compare(
                a,
                &[
                    "reflog",
                    "expire",
                    "--expire=1700000015",
                    "--dry-run",
                    "--all",
                ],
            )?;
            assert_eq!(log_view(a, "main")?, before);
            success(rgit(a).args(EXPIRE).output()?, EXPIRE);
            git(b, EXPIRE)?;
            assert_eq!(log_view(a, "main")?, log_view(b, "main")?, "{hash}/{refs}");
            assert_ne!(log_view(a, "main")?, before);
            let repo = rgit_core::Repository::discover_queries(a)?;
            let (_, rows) = repo.reflog(rgit_core::BStr::new(b"main"), usize::MAX)?;
            assert_eq!(rows.len(), 2);
            assert!(rows[1].old.is_null());
            assert_eq!(rows[0].old, rows[1].new);
            for args in [
                &[
                    "reflog",
                    "expire",
                    "--expire=never",
                    "--expire-unreachable=all",
                    "--stale-fix",
                    "--all",
                ][..],
                &["reflog", "expire", "--expire=all", "--all"],
            ] {
                success(rgit(a).args(args).output()?, args);
                git(b, args)?;
                for name in ["HEAD", "main"] {
                    assert_eq!(
                        log_view(a, name)?,
                        log_view(b, name)?,
                        "{hash}/{refs}: {args:?}"
                    );
                }
            }
            assert!(log_view(a, "HEAD")?.1.is_empty());

            git(a, &["switch", "--detach", "main"])?;
            commit(a, LATE, "detached", None)?;
            let args = [
                "reflog",
                "expire",
                "--dry-run",
                "--verbose",
                "--expire=never",
                "--expire-unreachable=all",
                "HEAD",
            ];
            compare(a, &args)?;
            git(a, &["tag", "retained-by-tag"])?;
            compare(a, &args)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn reflog_expire_crash_preserves_observable_log_and_allows_retry() -> Result {
    use lifecycle_support::crash::expect_abort;

    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let oracle = tempfile::tempdir()?;
            if !init(oracle.path(), hash, refs)? {
                continue;
            }
            expiration_fixture(oracle.path())?;
            let before = log_view(oracle.path(), "main")?;
            git(oracle.path(), EXPIRE)?;
            let after = log_view(oracle.path(), "main")?;
            let cuts: &[&str] = if refs == "files" {
                &[
                    "reflog-expire.before-publish",
                    "reflog-expire.files-log-published",
                    "lock.after-rename",
                ]
            } else {
                &[
                    "reflog-expire.before-publish",
                    "reftable.table-written",
                    "lock.after-rename",
                ]
            };
            for cut in cuts {
                let native = tempfile::tempdir()?;
                assert!(init(native.path(), hash, refs)?);
                expiration_fixture(native.path())?;
                let output = rgit(native.path())
                    .args(EXPIRE)
                    .env("RGIT_FAILPOINT", cut)
                    .output()?;
                expect_abort(&output, cut)?;
                let observed = log_view(native.path(), "main")?;
                match (*cut, refs) {
                    ("reflog-expire.files-log-published" | "lock.after-rename", "files") => {
                        assert_eq!(
                            observed,
                            (before.0.clone(), after.1.clone()),
                            "{hash}/{refs}/{cut}"
                        )
                    }
                    ("lock.after-rename", "reftable") => assert_eq!(observed, after),
                    _ => assert_eq!(observed, before, "{hash}/{refs}/{cut}"),
                }
                // The aborted child has exited. Remove only its known locks.
                let git = native.path().join(".git");
                if refs == "files" {
                    for lock in ["refs/heads/main.lock", "logs/refs/heads/main.lock"] {
                        if git.join(lock).exists() {
                            fs::remove_file(git.join(lock))?;
                        }
                    }
                } else {
                    let reftable = git.join("reftable");
                    for entry in fs::read_dir(reftable)? {
                        let entry = entry?;
                        if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                            fs::remove_file(entry.path())?;
                        }
                    }
                }
                success(rgit(native.path()).args(EXPIRE).output()?, EXPIRE);
                assert_eq!(
                    log_view(native.path(), "main")?,
                    after,
                    "{hash}/{refs}/{cut}"
                );
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn is_apfs(root: &Path) -> Result<bool> {
    let df = Command::new("df").arg("-P").arg(root).output()?;
    assert!(df.status.success(), "{df:?}");
    let info = String::from_utf8(df.stdout)?;
    let device = info
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().next())
        .ok_or("missing volume")?;
    let disk = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", device])
        .output()?;
    if !disk.status.success() || !String::from_utf8(disk.stdout)?.contains("<string>apfs</string>")
    {
        eprintln!("SKIP: fixture volume {device} is not APFS");
        return Ok(false);
    }
    Ok(true)
}

#[test]
fn native_apfs_reflog_expire_preserves_the_mapped_preimage() -> Result {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: reflog mmap oracle requires native macOS/APFS");
    #[cfg(target_os = "macos")]
    {
        let fixture = tempfile::tempdir()?;
        if !is_apfs(fixture.path())? {
            return Ok(());
        }
        for hash in ["sha1", "sha256"] {
            for refs in ["files", "reftable"] {
                for phase in ["live", "final-unmap"] {
                    let native = tempfile::tempdir_in(fixture.path())?;
                    let oracle = tempfile::tempdir_in(fixture.path())?;
                    let root = native.path();
                    if !init(root, hash, refs)? {
                        continue;
                    }
                    assert!(init(oracle.path(), hash, refs)?);
                    expiration_fixture(root)?;
                    expiration_fixture(oracle.path())?;
                    git(oracle.path(), EXPIRE)?;
                    let git_dir = root.join(".git");
                    let path = if refs == "files" {
                        git_dir.join("logs/refs/heads/main")
                    } else {
                        let dir = git_dir.join("reftable");
                        let list = fs::read_to_string(dir.join("tables.list"))?;
                        dir.join(list.lines().last().ok_or("missing reftable layer")?)
                    };
                    let script = r"
import mmap, subprocess, sys
path, phase, executable, root, *args = sys.argv[1:]
with open(path, 'r+b') as file:
    mapping = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_WRITE)
    old = mapping[:]
    mapping[0:1] = old[0:1]
if phase == 'final-unmap':
    mapping.close()
subprocess.run([executable, '-C', root, *args], check=True, timeout=30)
if phase == 'live':
    assert mapping[:] == old
    mapping.close()
";
                    let output = Command::new("python3")
                        .args(["-I", "-c", script])
                        .arg(path)
                        .arg(phase)
                        .arg(env!("CARGO_BIN_EXE_rgit"))
                        .arg(root)
                        .args(EXPIRE)
                        .output()?;
                    success(output, EXPIRE);
                    assert_eq!(
                        log_view(root, "main")?,
                        log_view(oracle.path(), "main")?,
                        "{hash}/{refs}/{phase}"
                    );
                    eprintln!("PASS: APFS reflog expiry {hash}/{refs}/{phase}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn mailmap_and_trailer_boundaries_match_c_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    assert!(init(root, "sha1", "files")?);
    let rules = b"# comment\nDefault <a@example.invalid>\n<new@example.invalid> <a@example.invalid>\nSpecific <specific@example.invalid> Alias <A@example.invalid>\nTrailing <other@example.invalid>\nignored\n";
    fs::write(root.join(".mailmap"), rules)?;
    let subdir = root.join("subdir");
    fs::create_dir(&subdir)?;
    git(root, &["config", "mailmap.file", "extra-map"])?;
    fs::write(
        root.join("extra-map"),
        b"From root <root@example.invalid>\n",
    )?;
    fs::write(
        subdir.join("extra-map"),
        b"From subdirectory <root@example.invalid>\n",
    )?;
    compare(&subdir, &["check-mailmap", "<root@example.invalid>"])?;
    let args = &["check-mailmap", "--stdin"];
    let mut contacts = Vec::new();
    for name in ["", "Alias", "ALIAS", "aLiAs", "Alias Other", "Unrelated"] {
        for email in [
            "a@example.invalid",
            "A@EXAMPLE.INVALID",
            "unknown@example.invalid",
            "",
        ] {
            writeln!(contacts, "{name} <{email}>")?;
        }
    }
    contacts.extend(b"a@example.invalid\r\n\nno brackets\nIncomplete <not@closed\n");
    compare_input(root, args, &contacts)?;

    for input in [
        &b""[..],
        b"Subject",
        b"Subject\n\n",
        b"Subject\n\nKey: value\n\n# comment",
        b"Subject\n---\npatch without trailing newline",
        b"Subject\n\nSigned-off-by: Name\nfolded?\n",
        b"Subject: starts with a colon\nKey: part of subject\n",
        b"Subject\n\nKey: a\n b\n\tc\n",
    ] {
        for opts in [
            &["interpret-trailers"][..],
            &["interpret-trailers", "--trailer", "Tag=one"],
            &["interpret-trailers", "--parse"],
        ] {
            compare_input(root, opts, input)?;
        }
    }
    let args = ["interpret-trailers", "--only-input", "--trailer=Tag:one"];
    assert!(
        !git_command(root)
            .args(args)
            .stdin(Stdio::null())
            .output()?
            .status
            .success()
    );
    assert!(
        !rgit(root)
            .args(args)
            .stdin(Stdio::null())
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn describe_distance_and_tag_preference_match_c_git_on_a_merge() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            commit(root, EARLY, "root", None)?;
            let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
            let make = |args: &[&str], time: &str| -> Result<String> {
                let mut command = git_command(root);
                timed(&mut command, time)
                    .args(["commit-tree", tree.trim()])
                    .args(args);
                Ok(String::from_utf8(success(command.output()?, args).stdout)?
                    .trim()
                    .to_owned())
            };
            let first = make(&["-p", "HEAD", "-m", "first"], MIDDLE)?;
            let side = make(&["-p", "HEAD", "-m", "side"], LATE)?;
            let merge = make(&["-p", &first, "-p", &side, "-m", "merge"], LATE)?;
            git(root, &["update-ref", "refs/heads/main", &merge])?;
            for (name, time, target) in [
                ("main-early", EARLY, first.as_str()),
                ("main-late", LATE, first.as_str()),
                ("side-tag", LATE, side.as_str()),
            ] {
                success(
                    timed(&mut git_command(root), time)
                        .args(["tag", "-am", name, name, target])
                        .output()?,
                    &["tag", name],
                );
            }
            for args in [
                &["describe", "--tags", "HEAD", "HEAD^"][..],
                &["describe", "--tags", "--first-parent", "HEAD"],
                &["describe", "--tags", "--exclude=main-*", "HEAD"],
                &[
                    "describe",
                    "--tags",
                    "--first-parent",
                    "--exclude=main-*",
                    "--always",
                    "HEAD",
                ],
            ] {
                compare(root, args)?;
            }
            // With only the merge ref available, the second parent uses ^2.
            compare(root, &["name-rev", "--refs=refs/heads/main", "HEAD^2"])?;
            git(root, &["tag", "merge-tip", &merge])?;
            compare(
                root,
                &[
                    "name-rev",
                    "--tags",
                    "--refs=merge-tip",
                    "--name-only",
                    "HEAD~2",
                ],
            )?;
        }
    }
    Ok(())
}

#[test]
fn stale_fix_removes_logs_referencing_a_commit_with_missing_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let native = tempfile::tempdir()?;
            let oracle = tempfile::tempdir()?;
            let (a, b) = (native.path(), oracle.path());
            if !init(a, hash, refs)? {
                continue;
            }
            assert!(init(b, hash, refs)?);
            for root in [a, b] {
                expiration_fixture(root)?;
                let blob =
                    String::from_utf8(git(root, &["rev-parse", "main@{1}:tracked"])?.stdout)?;
                let (prefix, leaf) = blob.trim().split_at(2);
                fs::remove_file(root.join(".git/objects").join(prefix).join(leaf))?;
            }
            let args = [
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=never",
                "--stale-fix",
                "main",
            ];
            success(rgit(a).args(args).output()?, &args);
            git(b, &args)?;
            assert_eq!(log_view(a, "main")?, log_view(b, "main")?);
            let remaining = String::from_utf8(log_view(a, "main")?.1)?;
            assert!(!remaining.contains("third"));
            assert!(remaining.contains("second"));
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn trailers_in_place_refuses_foreign_locks_and_recovers_after_crash() -> Result {
    use lifecycle_support::crash::expect_abort;

    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    assert!(init(root, "sha1", "files")?);
    let path = root.join("msg");
    let lock = root.join("msg.lock");
    let before = b"Message\n\nAcked-by: Original";
    let args = [
        "interpret-trailers",
        "--in-place",
        "--trailer=Acked-by:Added",
        "msg",
    ];
    let expected = via_stdin(
        &mut git_command(root),
        before,
        &["interpret-trailers", "--trailer=Acked-by:Added"],
    )?;
    fs::write(&path, before)?;
    fs::write(&lock, b"another writer")?;
    assert!(!rgit(root).args(args).output()?.status.success());
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(fs::read(&lock)?, b"another writer");
    fs::remove_file(&lock)?;

    for (cut, image) in [
        ("trailers.before-publish", before.as_slice()),
        ("lock.after-rename", expected.as_slice()),
    ] {
        fs::write(&path, before)?;
        let output = rgit(root).env("RGIT_FAILPOINT", cut).args(args).output()?;
        expect_abort(&output, cut)?;
        assert_eq!(fs::read(&path)?, image, "{cut}");
        if lock.exists() {
            fs::remove_file(&lock)?;
        }
        success(rgit(root).args(args).output()?, &args);
        assert_eq!(fs::read(&path)?, expected, "{cut}");
    }
    Ok(())
}

#[test]
fn native_apfs_trailers_use_visible_bytes_and_publish_a_replacement() -> Result {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: trailer mmap oracle requires native macOS/APFS");
    #[cfg(target_os = "macos")]
    {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !is_apfs(root)? {
            return Ok(());
        }
        let original = b"Message\n\nAcked-by: Before\n";
        let current = b"Message\n\nAcked-by: Mapped\n";
        let args = ["interpret-trailers", "--trailer=Acked-by:Added"];
        let expected = via_stdin(&mut git_command(root), current, &args)?;
        let path = root.join("msg");
        for phase in ["live", "final-unmap"] {
            fs::write(&path, original)?;
            let script = r"
import mmap, subprocess, sys
path, phase, executable = sys.argv[1:]
with open(path, 'r+b') as file:
    mapping = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_WRITE)
    offset = mapping[:].find(b'Before')
    assert offset != -1
    mapping[offset:offset+6] = b'Mapped'
    modified = mapping[:]
if phase == 'final-unmap':
    mapping.close()
subprocess.run([executable, 'interpret-trailers', '--in-place',
                '--trailer=Acked-by:Added', path], check=True, timeout=30)
if phase == 'live':
    assert mapping[:] == modified
    mapping.close()
";
            let output = Command::new("python3")
                .current_dir(root)
                .args(["-I", "-c", script])
                .arg(&path)
                .arg(phase)
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .output()?;
            success(output, &args);
            assert_eq!(fs::read(&path)?, expected, "{phase}");
            eprintln!("PASS: APFS trailer edit {phase}");
        }
    }
    Ok(())
}
