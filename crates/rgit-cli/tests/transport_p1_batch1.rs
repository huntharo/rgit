//! Transport P1. Each side mutates its own repository. C Git reads both stores.
use crate::support::{Result, fixture, git, git_command, rgit};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn run(root: &Path, ours: bool, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut cmd = if ours {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS");
        cmd
    } else {
        git_command(root)
    };
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn refs(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["for-each-ref", "--format=%(refname) %(objectname)"])?.stdout)
}
fn commit(root: &Path, msg: &str) -> Result {
    git(root, &["commit", "--allow-empty", "-m", msg])?;
    Ok(())
}

struct Pair {
    control: PathBuf,
    ours: PathBuf,
}
impl Pair {
    fn clones(root: &Path) -> Result<Self> {
        for name in ["control", "ours"] {
            git(root, &["clone", "--no-local", ".", name])?;
            let work = root.join(name);
            git(&work, &["config", "user.name", "Test"])?;
            git(&work, &["config", "user.email", "test@example.invalid"])?;
        }
        Ok(Self {
            control: root.join("control"),
            ours: root.join("ours"),
        })
    }
    fn receivers(root: &Path) -> Result<Self> {
        let pair = Self::clones(root)?;
        for (work, name) in [(&pair.control, "control.git"), (&pair.ours, "ours.git")] {
            git(root, &["clone", "--bare", ".", name])?;
            git(
                work,
                &["remote", "set-url", "origin", &format!("../{name}")],
            )?;
        }
        Ok(pair)
    }
    fn both(&self, args: &[&str]) -> Result {
        git(&self.control, args)?;
        git(&self.ours, args)?;
        Ok(())
    }
    fn check(&self, args: &[&str], success: bool) -> Result {
        let expected = git_command(&self.control).args(args).output()?;
        let actual = rgit(&self.ours, args)?;
        assert_eq!(
            expected.status.success(),
            success,
            "git {args:?} {expected:?}"
        );
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?} {actual:?} vs {expected:?}"
        );
        assert_eq!(refs(&self.ours)?, refs(&self.control)?, "{args:?}");
        if self.ours.with_extension("git").exists() {
            assert_eq!(
                refs(&self.ours.with_extension("git"))?,
                refs(&self.control.with_extension("git"))?,
                "{args:?}"
            );
        }
        Ok(())
    }
}

// upstream=t0411
#[test]
fn clone_from_partial_with_missing_blobs() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    git(root, &["config", "uploadpack.allowfilter", "true"])?;
    git(
        root,
        &[
            "clone",
            "--no-local",
            "--no-checkout",
            "--filter=blob:none",
            ".",
            "partial",
        ],
    )?;
    let partial = root.join("partial");
    let missing = git_command(&partial)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["cat-file", "-e", "HEAD:file.txt"])
        .output()?;
    assert!(!missing.status.success());
    // Independent partial sources prevent one client's lazy fetch from warming the other.
    git(
        root,
        &[
            "clone",
            "--no-local",
            "--no-checkout",
            "--filter=blob:none",
            ".",
            "second",
        ],
    )?;
    let control = git_command(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["clone", "--no-local", "partial", "control"])
        .output()?;
    assert!(!control.status.success());
    let out = rgit(root, &["clone", "--no-local", "second", "ours"])?;
    assert!(!out.status.success(), "{out:?}");
    assert!(!root.join("ours").exists());
    for source in ["partial", "second"] {
        git(&root.join(source), &["cat-file", "blob", "HEAD:file.txt"])?;
    }
    git(root, &["clone", "--no-local", "partial", "control"])?;
    let out = rgit(root, &["clone", "--no-local", "second", "ours"])?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(refs(&root.join("ours"))?, refs(&root.join("control"))?);
    assert_eq!(
        fs::read(root.join("ours/file.txt"))?,
        fs::read(root.join("control/file.txt"))?
    );
    git(&root.join("ours"), &["fsck", "--strict"])?;
    Ok(())
}

// upstream=t5200
#[test]
fn server_info_matches_peeled_tags_and_pack_inventory() -> Result {
    for hash in ["sha1", "sha256"] {
        let src = fixture(hash)?;
        let root = src.path();
        for args in [&["update-server-info"][..], &["update-server-info", "-f"]] {
            if args.len() > 1 {
                git(root, &["repack", "-ad"])?;
                git(root, &["branch", "new"])?;
            }
            git(root, args)?;
            let paths = [".git/info/refs", ".git/objects/info/packs"].map(|s| root.join(s));
            let expected = [fs::read(&paths[0])?, fs::read(&paths[1])?];
            for p in &paths {
                fs::write(p, b"stale\n")?;
            }
            let out = rgit(root, args)?;
            assert!(out.status.success(), "{out:?}");
            for (path, bytes) in paths.iter().zip(expected) {
                assert_eq!(fs::read(path)?, bytes);
            }
        }
        let lock = root.join(".git/info/refs.lock");
        fs::write(&lock, b"foreign")?;
        assert!(!rgit(root, &["update-server-info", "-f"])?.status.success());
        assert_eq!(fs::read(lock)?, b"foreign");
    }
    Ok(())
}

fn send(root: &Path, args: &[&str], input: &[u8], success: bool) -> Result {
    for (ours, dest) in [(false, "control.git"), (true, "ours.git")] {
        let args = [&["send-pack", dest][..], args].concat();
        let out = run(root, ours, &args, input)?;
        assert_eq!(out.status.success(), success, "{ours} {args:?} {out:?}");
        git(&root.join(dest), &["fsck", "--strict"])?;
    }
    assert_eq!(
        refs(&root.join("ours.git"))?,
        refs(&root.join("control.git"))?
    );
    Ok(())
}
fn empty_receivers(root: &Path) -> Result {
    for name in ["control.git", "ours.git"] {
        git(root, &["init", "--bare", "-b", "main", name])?;
    }
    Ok(())
}

// upstream=t5400
#[test]
fn send_pack_all_sends_heads_only() -> Result {
    let src = fixture("sha1")?;
    empty_receivers(src.path())?;
    send(src.path(), &["--all"], b"", true)
}

// upstream=t5404
#[test]
fn successful_push_creates_and_deletes_tracking_ref() -> Result {
    let src = fixture("sha256")?;
    let p = Pair::receivers(src.path())?;
    p.check(&["push", "origin", "main:published"], true)?;
    p.check(&["push", "origin", ":published"], true)
}

// upstream=t5405
#[test]
fn rewind_requires_force() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    empty_receivers(root)?;
    commit(root, "next")?;
    send(root, &["main"], b"", true)?;
    git(root, &["reset", "--hard", "HEAD^"])?;
    send(root, &["main"], b"", false)?;
    send(root, &["--force", "main"], b"", true)
}

// upstream=t5406
#[test]
fn receiver_rejection_preserves_both_tips() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    for work in [&p.ours, &p.control] {
        git(
            &work.with_extension("git"),
            &["config", "receive.denyDeletes", "true"],
        )?;
    }
    // The local transport refuses receiver policy before transfer.
    for (ours, work) in [(false, &p.control), (true, &p.ours)] {
        let old = refs(work)?;
        assert!(
            !run(work, ours, &["push", "origin", ":other"], b"")?
                .status
                .success()
        );
        assert_eq!(refs(work)?, old);
        assert_eq!(refs(&work.with_extension("git"))?, refs(src.path())?);
    }
    Ok(())
}

// upstream=t5408
#[test]
fn send_pack_stdin_combines_lines_and_arguments() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    empty_receivers(root)?;
    send(
        root,
        &["--stdin", "main"],
        b"other:topic\nrefs/tags/v1",
        true,
    )?;
    send(root, &["--stdin"], b":topic\n", true)?;
    send(root, &["--stdin", "--mirror"], b"main\n", false)
}

// upstream=t5410
#[test]
fn receive_pack_advertises_heads_and_rejects_malformed_commands() -> Result {
    let src = fixture("sha1")?;
    for ours in [false, true] {
        let root = src.path();
        let old = refs(root)?;
        let out = run(root, ours, &["receive-pack", "--advertise-refs", "."], b"")?;
        assert!(out.status.success(), "{out:?}");
        for line in String::from_utf8(old.clone())?.lines() {
            let (name, id) = line.split_once(' ').ok_or("ref")?;
            assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("{id} {name}")));
        }
        let bad = run(
            root,
            ours,
            &["receive-pack", "--stateless-rpc", "."],
            b"0008oops0000",
        )?;
        assert!(!bad.status.success(), "{bad:?}");
        assert_eq!(refs(root)?, old);
    }
    Ok(())
}

#[test]
fn pack_services_resolve_dot_from_equivalent_c_directories() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    // Keep the native canonical form (verbatim on Windows) alongside the
    // original TEMP spelling, which may contain a short directory name.
    let canonical = root.canonicalize()?;
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    let alias = nested.join("..");
    let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
    let main = format!("{} refs/heads/main", String::from_utf8(tip)?.trim());
    for service in ["receive-pack", "upload-pack"] {
        let args = [service, "--advertise-refs", "."];
        for directory in [root, canonical.as_path(), alias.as_path()] {
            let out = rgit(directory, &args)?;
            assert!(out.status.success(), "{service} {directory:?} {out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(&main),
                "{out:?}"
            );
        }
    }
    Ok(())
}

// upstream=t5501
#[test]
fn alternate_objects_support_fetch_and_push() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    let p = Pair::receivers(root)?;
    for work in [&p.control, &p.ours] {
        git(work, &["clone", "--shared", ".", "borrow"])?;
        assert!(work.join("borrow/.git/objects/info/alternates").is_file());
        git(
            &work.join("borrow"),
            &[
                "remote",
                "set-url",
                "origin",
                &format!(
                    "../../{}.git",
                    work.file_name().ok_or("client")?.to_string_lossy()
                ),
            ],
        )?;
        commit(work, "borrowed")?;
    }
    let b = Pair {
        control: p.control.join("borrow"),
        ours: p.ours.join("borrow"),
    };
    b.check(
        &[
            "push",
            "origin",
            "refs/remotes/origin/main:refs/heads/topic",
        ],
        true,
    )?;
    b.check(&["fetch", "origin"], true)?;
    assert_eq!(
        refs(&p.ours.with_extension("git"))?,
        refs(&p.control.with_extension("git"))?
    );
    git(&p.ours.with_extension("git"), &["fsck", "--strict"])?;
    Ok(())
}

// upstream=t5502
#[test]
fn quick_fetch_records_known_tip_without_another_pack() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    git(src.path(), &["branch", "alias"])?;
    let packs = || fs::read_dir(p.ours.join(".git/objects/pack")).map(Iterator::count);
    let before = packs()?;
    p.check(&["fetch", "-k", "origin"], true)?;
    assert_eq!(before, packs()?);
    assert_eq!(
        fs::read(p.ours.join(".git/FETCH_HEAD"))?,
        fs::read(p.control.join(".git/FETCH_HEAD"))?
    );
    Ok(())
}

// upstream=t5507
#[test]
fn local_remote_does_not_inherit_client_config() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    p.check(
        &["-c", "receive.denyDeletes=true", "push", "origin", ":other"],
        true,
    )
}

// upstream=t5511
#[test]
fn glob_negative_and_forced_refspecs_select_exact_destinations() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    git(src.path(), &["branch", "release/kept"])?;
    git(src.path(), &["branch", "release/private"])?;
    p.check(
        &[
            "fetch",
            "origin",
            "+refs/heads/release/*:refs/remotes/copy/*",
            "^refs/heads/release/private",
        ],
        true,
    )?;
    p.check(
        &["fetch", "origin", "refs/heads/*:refs/remotes/copy/one"],
        false,
    )?;
    p.check(
        &["fetch", "origin", "^refs/heads/main:refs/remotes/bad"],
        false,
    )
}

// upstream=t5518
#[test]
fn missing_fetch_source_is_fatal_without_ref_changes() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    commit(src.path(), "new tip")?;
    p.check(&["fetch", "origin", "missing"], false)?;
    p.check(&["fetch", "origin", "main"], true)
}

// upstream=t5522
#[cfg(unix)]
#[test]
fn pull_replaces_symlink_without_writing_through_it() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    std::os::unix::fs::symlink("file.txt", root.join("link"))?;
    git(root, &["add", "link"])?;
    git(root, &["commit", "-m", "link"])?;
    let p = Pair::clones(root)?;
    fs::remove_file(root.join("link"))?;
    fs::write(root.join("link"), "now regular")?;
    git(root, &["commit", "-am", "change kind"])?;
    p.check(&["pull", "--ff-only"], true)?;
    for name in ["link", "file.txt"] {
        assert_eq!(
            fs::read(p.ours.join(name))?,
            fs::read(p.control.join(name))?
        );
    }
    assert!(!p.ours.join("link").is_symlink());
    Ok(())
}

// upstream=t5524
#[test]
fn pull_log_describes_fetched_branch_and_incoming_subjects() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    p.both(&["commit", "--allow-empty", "-m", "local"])?;
    commit(src.path(), "remote one")?;
    commit(src.path(), "remote two")?;
    for (ours, work) in [(false, &p.control), (true, &p.ours)] {
        let out = run(work, ours, &["pull", "--no-rebase", "--log"], b"")?;
        assert!(out.status.success(), "{out:?}");
    }
    for fmt in ["--format=%B", "--format=%P %T"] {
        let show = |work: &Path| git(work, &["log", "-1", fmt]);
        assert_eq!(show(&p.ours)?.stdout, show(&p.control)?.stdout);
    }
    Ok(())
}

// upstream=t5525
#[test]
fn tagopt_defers_to_command_line_in_both_directions() -> Result {
    for (setting, override_flag) in [("--no-tags", "--tags"), ("--tags", "--no-tags")] {
        let src = fixture("sha1")?;
        let root = src.path();
        let p = Pair::clones(root)?;
        p.both(&["config", "remote.origin.tagOpt", setting])?;
        for (tag, args) in [
            ("initial", vec!["fetch"]),
            ("override", vec!["fetch", override_flag]),
        ] {
            commit(root, tag)?;
            git(root, &["tag", tag])?;
            git(root, &["tag", &format!("detached-{tag}"), "HEAD:file.txt"])?;
            p.check(&args, true)?;
        }
    }
    Ok(())
}

#[test]
fn fetch_tags_with_local_first_want_and_missing_annotated_tag() -> Result {
    for hash in ["sha1", "sha256"] {
        let src = fixture(hash)?;
        let root = src.path();
        let p = Pair::clones(root)?;
        // Both refs are new. The lightweight tag names a local blob, while
        // the annotated tag object must cross the transport.
        git(root, &["tag", "known", "HEAD:file.txt"])?;
        git(
            root,
            &["tag", "-a", "new", "-m", "annotated", "HEAD:file.txt"],
        )?;
        let known = git(root, &["rev-parse", "known"])?.stdout;
        let incoming = git(root, &["rev-parse", "new"])?.stdout;
        assert!(known < incoming, "local want must sort first for {hash}");
        p.check(&["fetch", "--tags"], true)?;
        git(&p.ours, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t5527
#[test]
fn fetch_odd_ref_preserves_complete_name() -> Result {
    let src = fixture("sha256")?;
    let p = Pair::clones(src.path())?;
    let odd = format!("refs/review/{}/{}", "a".repeat(72), "b".repeat(72));
    commit(src.path(), "review")?;
    git(src.path(), &["update-ref", &odd, "HEAD"])?;
    p.check(
        &[
            "fetch",
            "origin",
            &format!("{odd}:refs/remotes/review/answer"),
        ],
        true,
    )?;
    assert_eq!(
        fs::read(p.ours.join(".git/FETCH_HEAD"))?,
        fs::read(p.control.join(".git/FETCH_HEAD"))?
    );
    Ok(())
}

// upstream=t5528
#[test]
fn push_default_resolves_current_upstream_and_matching() -> Result {
    for mode in ["current", "upstream", "simple", "matching", "nothing"] {
        let src = fixture("sha1")?;
        let p = Pair::receivers(src.path())?;
        p.both(&["config", "branch.main.merge", "refs/heads/other"])?;
        p.both(&["commit", "--allow-empty", "-m", "advanced"])?;
        p.both(&["branch", "other"])?;
        p.both(&["branch", "local-only"])?;
        p.check(
            &["-c", &format!("push.default={mode}"), "push"],
            !matches!(mode, "nothing" | "simple"),
        )?;
    }
    Ok(())
}

// upstream=t5529
#[test]
fn push_bad_source_and_absent_delete_fail_without_publication() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    p.check(&["push", "origin", "missing:main"], false)?;
    p.check(&["push", "origin", "--delete", "missing"], false)?;
    p.check(&["push", "origin", ":refs/heads/missing"], true)
}

// upstream=t5530
#[test]
fn upload_pack_rejects_unavailable_want() -> Result {
    let src = fixture("sha1")?;
    let want = format!("want {}\n", "1".repeat(40));
    let input = format!("{:04x}{want}00000009done\n", want.len() + 4);
    for ours in [false, true] {
        let out = run(
            src.path(),
            ours,
            &["upload-pack", "--stateless-rpc", "."],
            input.as_bytes(),
        )?;
        assert!(!out.status.success(), "{out:?}");
        assert!(!out.stdout.windows(4).any(|w| w == b"PACK"));
    }
    Ok(())
}

// upstream=t5532
#[test]
fn proxy_configuration_is_refused_even_for_local_fetch() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    p.both(&["config", "core.gitProxy", "unavailable-proxy"])?;
    commit(src.path(), "remote")?;
    let old = refs(&p.ours)?;
    git(&p.control, &["fetch"])?;
    assert_ne!(refs(&p.control)?, old);
    let out = rgit(&p.ours, &["fetch"])?;
    assert_eq!(out.status.code(), Some(128), "{out:?}");
    assert_eq!(refs(&p.ours)?, old);
    Ok(())
}

// upstream=t5533
#[test]
fn tracking_lease_requires_inclusion_but_explicit_expectation_does_not() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    commit(src.path(), "someone else")?;
    for name in ["ours.git", "control.git"] {
        git(src.path(), &["push", name, "main"])?;
    }
    p.both(&["commit", "--allow-empty", "-m", "ours"])?;
    p.check(&["push", "--force-with-lease", "origin", "main"], false)?;
    p.both(&["fetch"])?;
    p.check(
        &[
            "push",
            "--force-with-lease",
            "--force-if-includes",
            "origin",
            "main",
        ],
        false,
    )?;
    p.check(
        &[
            "push",
            "--force-with-lease=main:origin/main",
            "--force-if-includes",
            "origin",
            "main",
        ],
        true,
    )?;
    Ok(())
}

// upstream=t5534
#[test]
fn signed_push_policy_distinguishes_required_from_optional() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    p.check(&["push", "--signed", "origin", "main:required"], false)?;
    p.check(
        &["push", "--signed=if-asked", "origin", "main:optional"],
        true,
    )?;
    p.check(&["push", "--no-signed", "origin", "main:plain"], true)
}

// upstream=t5536
#[test]
fn directory_file_conflict_preserves_existing_tracking_ref() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    p.both(&["update-ref", "refs/remotes/origin/topic", "HEAD"])?;
    git(src.path(), &["branch", "topic/sub"])?;
    p.check(&["fetch"], false)
}

#[cfg(debug_assertions)]
#[test]
fn server_info_crash_exposes_only_complete_files_and_retries() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, with_failpoint};
    for (point, published) in [
        ("transport.server-info-before-rename", false),
        ("transport.server-info-published", true),
    ] {
        let src = fixture("sha1")?;
        let root = src.path();
        git(root, &["repack", "-ad"])?;
        git(root, &["update-server-info"])?;
        let names = [".git/info/refs", ".git/objects/info/packs"];
        let expected = [
            fs::read(root.join(names[0]))?,
            fs::read(root.join(names[1]))?,
        ];
        for name in names {
            fs::write(root.join(name), b"old")?;
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C").arg(root).arg("update-server-info");
        with_failpoint(&mut cmd, point);
        expect_abort(&cmd.output()?, point)?;
        for (i, name) in names.iter().enumerate() {
            let lock = root.join(format!("{name}.lock"));
            let visible = i == 0 && published;
            let contents: &[u8] = if visible { &expected[i] } else { b"old" };
            assert_eq!(fs::read(root.join(name))?, contents);
            assert_eq!(lock.exists(), !visible);
            if !visible {
                assert_eq!(fs::read(&lock)?, expected[i]);
                fs::remove_file(lock)?;
            }
        }
        assert!(rgit(root, &["update-server-info"])?.status.success());
        for (name, bytes) in names.iter().zip(expected) {
            assert_eq!(fs::read(root.join(name))?, bytes);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn server_info_replaces_mapped_stale_bytes_on_apfs() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let src = fixture("sha256")?;
        let root = src.path();
        git(root, &["update-server-info"])?;
        let path = root.join(".git/info/refs");
        let expected = fs::read(&path)?;
        fs::hard_link(&path, root.join("mapped"))?;
        let output = Command::new("python3")
            .arg("-I")
            .arg(&helper)
            .arg(root)
            .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(root)
            .arg("update-server-info")
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let report = String::from_utf8(output.stdout)?;
        eprintln!("{report}");
        if report.contains("STATUS SKIP") {
            continue;
        }
        assert!(
            report.contains("STATUS PASS") && report.contains("RESULT 0 "),
            "{report}"
        );
        assert_eq!(fs::read(path)?, expected);
        assert_ne!(fs::read(root.join("mapped"))?, expected);
    }
    Ok(())
}

#[test]
fn explicit_tag_replacement_needs_force() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    commit(src.path(), "later")?;
    git(src.path(), &["tag", "-f", "v1"])?;
    p.check(&["fetch", "origin", "refs/tags/v1:refs/tags/v1"], false)?;
    p.check(&["fetch", "origin", "+refs/tags/v1:refs/tags/v1"], true)
}

#[test]
fn inclusion_accepts_a_previously_checked_out_tip() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    commit(src.path(), "upstream")?;
    for name in ["ours.git", "control.git"] {
        git(src.path(), &["push", name, "main"])?;
    }
    p.both(&["fetch"])?;
    p.both(&["config", "push.useForceIfIncludes", "true"])?;
    p.both(&["commit", "--allow-empty", "-m", "local"])?;
    p.check(&["push", "--force-with-lease", "origin", "main"], false)?;
    p.both(&["reset", "--hard", "origin/main"])?;
    p.both(&["reset", "--hard", "HEAD^"])?;
    p.check(
        &[
            "push",
            "--force-with-lease",
            "--force-if-includes",
            "origin",
            "main",
        ],
        true,
    )
}

#[test]
fn configured_negative_fetch_excludes_private_branches() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    p.both(&[
        "config",
        "--add",
        "remote.origin.fetch",
        "^refs/heads/private/*",
    ])?;
    git(src.path(), &["branch", "private/hidden"])?;
    git(src.path(), &["branch", "public"])?;
    p.check(&["fetch", "origin"], true)
}

#[test]
fn wildcard_push_uses_configured_mapping_unless_overridden() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::receivers(src.path())?;
    p.both(&["branch", "release/one"])?;
    p.both(&["branch", "release/two"])?;
    p.both(&[
        "config",
        "remote.origin.push",
        "refs/heads/release/*:refs/heads/staging/*",
    ])?;
    p.check(&["push", "origin"], true)?;
    p.check(
        &["push", "origin", "refs/heads/release/*:refs/heads/final/*"],
        true,
    )
}

#[test]
fn local_branch_fetch_exit_status_distinguishes_force_and_checked_out_head() -> Result {
    let src = fixture("sha1")?;
    let p = Pair::clones(src.path())?;
    p.both(&["branch", "snapshot"])?;
    commit(src.path(), "new")?;
    p.check(
        &["fetch", "origin", "refs/heads/main:refs/heads/snapshot"],
        true,
    )?;
    p.check(
        &["fetch", "origin", "refs/heads/other:refs/heads/snapshot"],
        false,
    )?;
    p.check(
        &["fetch", "origin", "+refs/heads/other:refs/heads/snapshot"],
        true,
    )?;
    p.check(
        &["fetch", "origin", "+refs/heads/main:refs/heads/main"],
        false,
    )
}
