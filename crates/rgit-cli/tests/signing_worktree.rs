//! Independent C Git and OpenSSH oracles for signed objects and registrations.

#[allow(unused_imports)]
use crate::lifecycle_support;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use lifecycle_support::proc::{Result, describe, identity, isolate, run_within};

const TIME: i64 = 1_700_000_000;
const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

pub(super) struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    pub(super) root: PathBuf,
    gpg_home: PathBuf,
}

impl Fixture {
    pub(super) fn new(hash: &str, backend: &str) -> Result<Self> {
        let fixture = Self::unborn(hash, backend)?;
        fs::write(fixture.root.join("tracked"), b"tracked bytes\n")?;
        fixture.git(&["add", "tracked"])?;
        fixture.git(&["commit", "-qm", "baseline"])?;
        Ok(fixture)
    }

    fn unborn(hash: &str, backend: &str) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = dunce::canonicalize(temp.path())?;
        let root = home.join("repo");
        let gpg_home = home.join("gnupg");
        fs::create_dir(&root)?;
        let fixture = Self {
            _temp: temp,
            home,
            root,
            gpg_home,
        };
        fixture.git(&[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])?;
        Ok(fixture)
    }

    pub(super) fn command(&self, program: &str, root: &Path) -> Command {
        let mut command = Command::new(program);
        command.current_dir(root);
        isolate(&mut command, &self.home);
        identity(&mut command, TIME);
        command.env("TZ", "UTC");
        command
            .env("GNUPGHOME", &self.gpg_home)
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("GIT_CONFIG_PARAMETERS");
        command
    }

    pub(super) fn git(&self, args: &[&str]) -> Result<Output> {
        self.run("git", &self.root, args, Some(0))
    }

    pub(super) fn rgit(&self, args: &[&str], status: i32) -> Result<Output> {
        self.run(env!("CARGO_BIN_EXE_rgit"), &self.root, args, Some(status))
    }

    pub(super) fn run(
        &self,
        program: &str,
        root: &Path,
        args: &[&str],
        status: Option<i32>,
    ) -> Result<Output> {
        let output = run_within(
            self.command(program, root).args(args),
            lifecycle_support::proc::DEADLINE,
        )?;
        assert_eq!(
            output.status.code(),
            status,
            "{program} {args:?}: {}",
            describe(&output)
        );
        Ok(output)
    }

    pub(super) fn input(&self, program: &str, args: &[&str], bytes: &[u8]) -> Result<Output> {
        let mut child = self
            .command(program, &self.root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("child stdin")?.write_all(bytes)?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            describe(&output)
        );
        Ok(output)
    }

    fn hash_object(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        let output = self.input("git", &["hash-object", "-w", "--stdin", "-t", kind], bytes)?;
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn ssh(&self, algorithm: &str, extra: &[&str]) -> Result {
        self.run(
            "ssh-keygen",
            &self.root,
            &[
                &["-q", "-t", algorithm, "-N", "", "-f", "signing-key"][..],
                extra,
            ]
            .concat(),
            Some(0),
        )?;
        self.git(&["config", "gpg.format", "ssh"])?;
        self.git(&["config", "user.signingKey", "signing-key"])?;
        self.git(&["config", "gpg.ssh.allowedSignersFile", "allowed-signers"])?;
        // Use complete UTC timestamps for the OpenSSH versions in release CI.
        self.allowed(
            r#"namespaces="git",valid-after="20230101000000Z",valid-before="20240101000000Z""#,
        )
    }

    fn allowed(&self, options: &str) -> Result {
        let key = fs::read(self.root.join("signing-key.pub"))?;
        let line = [
            b"fixture@example.invalid,other@example.invalid ".as_slice(),
            options.as_bytes(),
            b" ",
            &key,
        ]
        .concat();
        fs::write(self.root.join("allowed-signers"), line)?;
        Ok(())
    }
}

fn working_ssh_keygen() -> bool {
    Command::new("ssh-keygen").arg("-?").output().is_ok()
}

#[test]
fn real_openpgp_round_trips_with_git() -> Result {
    let version = Command::new("gpg")
        .arg("--version")
        .env("LC_ALL", "C")
        .env_remove("GNUPGHOME")
        .output()
        .ok()
        .filter(|output| output.status.success());
    let Some(version) = version else {
        eprintln!("SKIP real OpenPGP interoperability: gpg is unavailable");
        return Ok(());
    };
    let mut fixture = Fixture::new("sha256", "reftable")?;
    let gpg_home = fixture.home.join("gnupg");
    fs::create_dir(&gpg_home)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&gpg_home, fs::Permissions::from_mode(0o700))?;
    }
    let msys = cfg!(windows)
        && String::from_utf8_lossy(&version.stdout)
            .lines()
            .any(|line| {
                line.strip_prefix("Home:")
                    .is_some_and(|home| home.trim_start().starts_with('/'))
            });
    fixture.gpg_home = gnupg_home(&gpg_home, msys)?;
    let identity = "Oracle <oracle@example.invalid>";
    fixture.run(
        "gpg",
        &fixture.root,
        &[
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            identity,
            "ed25519",
            "sign",
            "0",
        ],
        Some(0),
    )?;
    fixture.git(&["config", "user.signingKey", identity])?;
    fixture.rgit(&["commit", "-S", "--allow-empty", "-m", "rgit signed"], 0)?;
    fixture.git(&["verify-commit", "HEAD"])?;
    fixture.rgit(&["tag", "-s", "-m", "rgit signed", "rgit-tag"], 0)?;
    fixture.git(&["verify-tag", "rgit-tag"])?;
    fixture.git(&["commit", "-S", "--allow-empty", "-m", "Git signed"])?;
    fixture.rgit(&["verify-commit", "--raw", "HEAD"], 0)?;
    fixture.git(&["tag", "-s", "-m", "Git signed", "git-tag"])?;
    fixture.rgit(&["verify-tag", "git-tag"], 0)?;
    fixture.git(&["fsck", "--strict"])?;
    Ok(())
}

fn gnupg_home(path: &Path, msys: bool) -> Result<PathBuf> {
    if !msys {
        return Ok(path.to_owned());
    }
    // Git for Windows' GnuPG treats its home as a POSIX path, even when
    // inherited from a native Windows parent.
    let path = path.to_str().ok_or("GnuPG fixture path is not UTF-8")?;
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    match path.as_bytes() {
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic() => {
            Ok(PathBuf::from(format!(
                "/{}/{}",
                char::from(drive.to_ascii_lowercase()),
                path[3..].replace('\\', "/")
            )))
        }
        _ => Err("MSYS2 GnuPG fixture requires an absolute drive path".into()),
    }
}

#[test]
fn gnupg_home_matches_the_programs_path_syntax() -> Result {
    for native in [r"C:\Users\Test User\gnupg", r"\\?\C:\Users\Test User\gnupg"] {
        assert_eq!(
            gnupg_home(Path::new(native), true)?.as_os_str(),
            "/c/Users/Test User/gnupg"
        );
        assert_eq!(gnupg_home(Path::new(native), false)?.as_os_str(), native);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn mock_gpg_and_gpgsm_across_object_and_reference_formats() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (format, armor, program) in [
                ("openpgp", "PGP SIGNATURE", "gpg.openpgp.program"),
                ("x509", "SIGNED MESSAGE", "gpg.x509.program"),
            ] {
                let fixture = Fixture::new(hash, backend)?;
                let tool = fixture.home.join("gpg-fixture");
                crate::support::write_executable(
                    &tool,
                    format!(
                        r#"#!/bin/sh
set -eu
test "$1" = --status-fd=2
key=0123456789ABCDEF
fingerprint=0123456789ABCDEF012345670123456789ABCDEF
while [ "$#" -gt 0 ]; do
  case "$1" in
    --detach-sign)
      printf '%s\n' '-----BEGIN {armor}-----'
      cksum
      printf '%s\n' '-----END {armor}-----'
      printf '[GNUPG:] SIG_CREATED D 22 8 00 1700000000 %s\n' "$fingerprint" >&2
      exit 0 ;;
    --verify)
      test "$3" = -
      actual=$(cksum)
      expected=$(sed -n '2p' "$2")
      if [ "$actual" != "$expected" ]; then
        printf '[GNUPG:] BADSIG %s oracle\n' "$key" >&2
        exit 1
      fi
      printf '[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG %s Oracle\n' "$key" >&2
      printf '[GNUPG:] VALIDSIG %s 2023-11-14 1700000000 0 4 0 22 8 00 1123456789ABCDEF012345670123456789ABCDEF\n' "$fingerprint" >&2
      printf '[GNUPG:] TRUST_FULLY 0 fixture\n' >&2
      printf 'actual verifier diagnostics\n' >&2
      exit 0 ;;
  esac
  shift
done
exit 2
"#
                    ),
                )?;
                fixture.git(&["config", "gpg.format", format])?;
                fixture.git(&[
                    "config",
                    program,
                    tool.to_str().ok_or("mock path encoding")?,
                ])?;
                fixture.git(&["config", "commit.gpgSign", "true"])?;
                fixture.git(&["config", "tag.gpgSign", "true"])?;
                fixture.git(&["branch", "unsigned"])?;
                fixture.rgit(&["commit", "--allow-empty", "-m", "signed"], 0)?;
                let script = fs::read_to_string(&tool)?;
                for (level, expected) in [
                    ("UNDEFINED", "U|undefined"),
                    ("MARGINAL", "G|marginal"),
                    ("ULTIMATE", "G|ultimate"),
                    ("FULLY", "G|fully"),
                ] {
                    fs::write(
                        &tool,
                        script.replace("TRUST_FULLY", &format!("TRUST_{level}")),
                    )?;
                    let pretty =
                        fixture.rgit(&["log", "-1", "--format=%G?|%GT|%GK|%GF|%GP|%GS|%GG"], 0)?;
                    assert_eq!(
                        String::from_utf8(pretty.stdout)?,
                        format!(
                            "{expected}|0123456789ABCDEF|0123456789ABCDEF012345670123456789ABCDEF|1123456789ABCDEF012345670123456789ABCDEF|Oracle|actual verifier diagnostics\n\n"
                        )
                    );
                }
                let diagnostics = fixture.rgit(&["verify-commit", "--raw", "HEAD"], 0)?.stderr;
                assert!(diagnostics.windows(7).any(|bytes| bytes == b"GOODSIG"));
                fixture.rgit(&["tag", "-u", "test-id", "-m", "signed", "signed-tag"], 0)?;
                fixture.rgit(&["verify-tag", "signed-tag"], 0)?;
                let log = fixture.rgit(&["log", "-n", "1", "--show-signature"], 0)?;
                assert!(String::from_utf8_lossy(&log.stdout).contains("signature for Oracle"));
                fixture.rgit(&["switch", "unsigned"], 0)?;
                fixture.git(&["config", "commit.gpgSign", "false"])?;
                fixture.rgit(&["merge", "--verify-signatures", "main"], 0)?;
                fixture.rgit(&["commit", "--allow-empty", "-m", "unsigned"], 0)?;
                fixture.rgit(&["verify-commit", "HEAD"], 1)?;
                if hash == "sha256" && backend == "reftable" {
                    fixture.git(&["branch", "base", "main^"])?;
                    for branch in ["left", "right", "unsigned-side"] {
                        fixture.rgit(&["switch", "-c", branch, "base"], 0)?;
                        fs::write(fixture.root.join(branch), branch)?;
                        fixture.rgit(&["add", branch], 0)?;
                        if branch == "unsigned-side" {
                            fixture.rgit(&["commit", "-m", branch], 0)?;
                        } else {
                            fixture.rgit(&["commit", "-S", "-m", branch], 0)?;
                        }
                    }
                    fixture.rgit(&["switch", "-c", "octopus", "base"], 0)?;
                    let before = fixture.git(&["rev-parse", "HEAD"])?.stdout;
                    fixture.rgit(
                        &["merge", "--verify-signatures", "left", "unsigned-side"],
                        128,
                    )?;
                    assert_eq!(fixture.git(&["rev-parse", "HEAD"])?.stdout, before);
                    assert!(!fixture.root.join("left").exists());
                    fixture.rgit(&["merge", "--verify-signatures", "left", "right"], 0)?;
                    assert_eq!(
                        fixture.git(&["rev-parse", "HEAD^1"])?.stdout,
                        fixture.git(&["rev-parse", "left"])?.stdout
                    );
                    assert_eq!(
                        fixture.git(&["rev-parse", "HEAD^2"])?.stdout,
                        fixture.git(&["rev-parse", "right"])?.stdout
                    );
                }
                fixture.git(&["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

fn verified(output: &Output) -> Result {
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Good \"git\" signature for fixture@example.invalid"),
        "{}",
        describe(output)
    );
    Ok(())
}

#[test]
fn ssh_signing_round_trips_with_git_across_object_and_reference_formats() -> Result {
    if !working_ssh_keygen() {
        eprintln!("SKIP: ssh-keygen is unavailable");
        return Ok(());
    }
    for hash in HASHES {
        for backend in BACKENDS {
            let f = Fixture::new(hash, backend)?;
            f.ssh("ed25519", &[])?;
            f.rgit(
                &[
                    "commit",
                    "-Ssigning-key",
                    "--allow-empty",
                    "-m",
                    "rgit signed",
                ],
                0,
            )?;
            f.rgit(&["tag", "-s", "-m", "rgit signed", "rgit-signed"], 0)?;
            verified(&f.git(&["verify-commit", "HEAD"])?)?;
            verified(&f.git(&["verify-tag", "rgit-signed"])?)?;
            let git_copy = f.input(
                "git",
                &["commit-tree", "-S", "HEAD^{tree}", "-p", "HEAD^"],
                b"rgit signed\n",
            )?;
            assert_eq!(git_copy.stdout, f.git(&["rev-parse", "HEAD"])?.stdout);
            let rgit_commit = f.git(&["cat-file", "commit", "HEAD"])?.stdout;
            let header = if hash == "sha256" {
                b"gpgsig-sha256 ".as_slice()
            } else {
                b"gpgsig "
            };
            assert!(
                rgit_commit
                    .split(|&byte| byte == b'\n')
                    .any(|line| line.starts_with(header))
            );
            f.git(&["fsck", "--strict"])?;

            f.git(&["commit", "-q", "-S", "--allow-empty", "-m", "git signed"])?;
            f.git(&["tag", "-s", "-m", "git signed", "git-signed"])?;
            let verbose = f.rgit(&["verify-commit", "--raw", "-v", "HEAD", "HEAD^"], 0)?;
            verified(&verbose)?;
            assert_eq!(
                verbose.stdout,
                f.git(&["verify-commit", "--raw", "-v", "HEAD", "HEAD^"])?
                    .stdout
            );
            let verbose = f.rgit(&["verify-tag", "-v", "git-signed", "rgit-signed"], 0)?;
            verified(&verbose)?;
            assert_eq!(
                verbose.stdout,
                f.git(&["verify-tag", "-v", "git-signed", "rgit-signed"])?
                    .stdout
            );
            for args in [
                &["log", "-n", "1", "--show-signature"][..],
                &["show", "-s", "--show-signature", "git-signed"],
            ] {
                let shown = f.rgit(args, 0)?;
                assert!(String::from_utf8_lossy(&shown.stdout).contains("Good \"git\" signature"));
            }

            for (kind, revision, marker) in [
                ("commit", "HEAD", b"git signed\n".as_slice()),
                ("tag", "git-signed", b"git signed\n".as_slice()),
            ] {
                let original = f.git(&["cat-file", kind, revision])?.stdout;
                let command = if kind == "commit" {
                    "verify-commit"
                } else {
                    "verify-tag"
                };
                let mut tampered = original.clone();
                let position = original
                    .windows(marker.len())
                    .position(|window| window == marker)
                    .ok_or("missing signed message")?;
                tampered[position] = b'G';
                let oid = f.hash_object(kind, &tampered)?;
                f.rgit(&[command, &oid], 1)?;

                let payload = f.git(&[command, "-v", revision])?.stdout;
                let input = format!("namespace-{kind}");
                fs::write(f.root.join(&input), &payload)?;
                f.run(
                    "ssh-keygen",
                    &f.root,
                    &["-Y", "sign", "-f", "signing-key", "-n", "file", &input],
                    Some(0),
                )?;
                // Git object headers and signature lines use LF on every platform.
                let armor = fs::read(f.root.join(format!("{input}.sig")))?;
                let mut wrong = Vec::new();
                for line in armor
                    .strip_suffix(b"\n")
                    .unwrap_or(&armor)
                    .split(|&byte| byte == b'\n')
                {
                    wrong.extend_from_slice(line.strip_suffix(b"\r").unwrap_or(line));
                    wrong.push(b'\n');
                }
                let wrong_object = if kind == "tag" {
                    [payload.as_slice(), &wrong].concat()
                } else {
                    replace_commit_signature(&original, header, &wrong)?
                };
                let oid = f.hash_object(kind, &wrong_object)?;
                let wrong = f.rgit(&[command, &oid], 1)?;
                assert!(
                    String::from_utf8_lossy(&wrong.stderr).contains("Namespace"),
                    "{kind}: {}",
                    describe(&wrong)
                );
            }

            for options in [
                "namespaces=\"file\"",
                "namespaces=\"*,!git\"",
                "valid-before=\"20230101000000Z\"",
                "valid-after=\"20240101000000Z\"",
                "valid-after=\"20231114221320Z\",valid-before=\"20231114221320Z\"",
                "cert-authority",
            ] {
                f.allowed(options)?;
                let commit = f.rgit(&["verify-commit", "HEAD"], 1)?;
                let tag = f.rgit(&["verify-tag", "git-signed"], 1)?;
                if options.contains("20231114221320Z") {
                    for output in [commit, tag] {
                        assert!(
                            String::from_utf8_lossy(&output.stderr)
                                .contains("invalid allowed signers validity window"),
                            "{}",
                            describe(&output)
                        );
                    }
                }
            }
            fs::write(f.root.join("allowed-signers"), b"# empty trust list\n")?;
            f.rgit(&["verify-commit", "HEAD"], 1)?;
            f.rgit(&["verify-tag", "git-signed"], 1)?;
        }
    }
    Ok(())
}

fn replace_commit_signature(commit: &[u8], header: &[u8], armor: &[u8]) -> Result<Vec<u8>> {
    let mut result = Vec::new();
    let mut replaced = false;
    let mut previous_signature = false;
    for line in commit.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(header) {
            replaced = true;
            previous_signature = true;
            result.extend_from_slice(header);
            for (index, line) in armor.split_inclusive(|&byte| byte == b'\n').enumerate() {
                if index > 0 {
                    result.push(b' ');
                }
                result.extend_from_slice(line);
            }
        } else if !previous_signature || !line.starts_with(b" ") {
            previous_signature = false;
            result.extend_from_slice(line);
        }
    }
    assert!(replaced);
    Ok(result)
}

#[test]
fn ssh_signing_config_overrides_and_supported_key_algorithms() -> Result {
    if !working_ssh_keygen() {
        eprintln!("SKIP: ssh-keygen is unavailable");
        return Ok(());
    }
    for (algorithm, extra) in [("ecdsa", &["-b", "256"][..]), ("rsa", &["-b", "2048"][..])] {
        let f = Fixture::new("sha1", "files")?;
        f.ssh(algorithm, extra)?;
        f.git(&["config", "commit.gpgSign", "true"])?;
        f.git(&["config", "tag.gpgSign", "true"])?;
        f.rgit(&["commit", "--allow-empty", "-m", "default signature"], 0)?;
        verified(&f.git(&["verify-commit", "HEAD"])?)?;
        f.rgit(&["tag", "-m", "default signature", "signed"], 0)?;
        verified(&f.git(&["verify-tag", "signed"])?)?;
        f.git(&["tag", "-s", "-m", "git signature", "git-signed"])?;
        verified(&f.rgit(&["verify-tag", "git-signed"], 0)?)?;
        f.rgit(
            &["commit", "--amend", "--allow-empty", "--no-edit", "-S"],
            0,
        )?;
        verified(&f.git(&["verify-commit", "HEAD"])?)?;
        let head = f.git(&["rev-parse", "HEAD"])?.stdout;
        let object_count = f.git(&["count-objects", "-v"])?.stdout;
        f.run(
            "ssh-keygen",
            &f.root,
            &[
                "-q",
                "-t",
                "ed25519",
                "-a",
                "1",
                "-N",
                "fixture-password",
                "-f",
                "encrypted-key",
            ],
            Some(0),
        )?;
        for (key, format) in [
            ("key::ssh-ed25519 public", "ssh"),
            ("missing-key", "ssh"),
            ("encrypted-key", "ssh"),
            ("signing-key", "openpgp"),
        ] {
            f.git(&["config", "user.signingKey", key])?;
            f.git(&["config", "gpg.format", format])?;
            f.rgit(&["commit", "--allow-empty", "-m", "refused"], 128)?;
            assert_eq!(f.git(&["rev-parse", "HEAD"])?.stdout, head);
            f.rgit(&["tag", "-s", "-m", "refused", "refused"], 128)?;
            assert!(f.git(&["tag", "--list", "refused"])?.stdout.is_empty());
            assert_eq!(f.git(&["count-objects", "-v"])?.stdout, object_count);
        }
        f.rgit(
            &["commit", "--no-gpg-sign", "--allow-empty", "-m", "unsigned"],
            0,
        )?;
        f.rgit(&["tag", "--no-sign", "-m", "unsigned", "unsigned"], 0)?;
        f.rgit(&["verify-commit", "HEAD"], 1)?;
        f.rgit(&["verify-tag", "unsigned"], 1)?;
    }
    Ok(())
}

#[test]
fn signed_commit_all_stages_tracked_content_and_refuses_invalid_keys_before_writes() -> Result {
    if !working_ssh_keygen() {
        eprintln!("SKIP: ssh-keygen is unavailable");
        return Ok(());
    }
    for hash in HASHES {
        for backend in BACKENDS {
            let f = Fixture::new(hash, backend)?;
            f.ssh("ed25519", &[])?;
            fs::write(f.root.join("tracked"), b"staged by signed commit\n")?;
            fs::write(f.root.join("untracked"), b"leave this untracked\n")?;

            let head = f.git(&["rev-parse", "HEAD"])?.stdout;
            let index = fs::read(f.root.join(".git/index"))?;
            let objects = f.git(&["count-objects", "-v"])?.stdout;
            f.rgit(&["commit", "-a", "-Smissing-key", "-m", "unpublished"], 128)?;
            assert_eq!(f.git(&["rev-parse", "HEAD"])?.stdout, head);
            assert_eq!(fs::read(f.root.join(".git/index"))?, index);
            assert_eq!(f.git(&["count-objects", "-v"])?.stdout, objects);

            f.rgit(&["commit", "-a", "-S", "-m", "signed tracked changes"], 0)?;
            verified(&f.git(&["verify-commit", "HEAD"])?)?;
            assert_eq!(
                f.git(&["show", "HEAD:tracked"])?.stdout,
                b"staged by signed commit\n"
            );
            assert_eq!(
                f.git(&["show", ":tracked"])?.stdout,
                b"staged by signed commit\n"
            );
            assert!(f.git(&["ls-files", "untracked"])?.stdout.is_empty());

            fs::write(f.root.join("tracked"), b"staged by signed amend\n")?;
            f.rgit(&["commit", "--amend", "--no-edit", "-a", "-S"], 0)?;
            verified(&f.git(&["verify-commit", "HEAD"])?)?;
            assert_eq!(
                f.git(&["show", "HEAD:tracked"])?.stdout,
                b"staged by signed amend\n"
            );
            assert_eq!(
                f.git(&["show", ":tracked"])?.stdout,
                b"staged by signed amend\n"
            );
            assert_eq!(f.git(&["rev-parse", "HEAD^"])?.stdout, head);
            f.git(&["fsck", "--strict"])?;
        }
    }
    Ok(())
}

fn shown(f: &Fixture) -> Result {
    let args = ["worktree", "list", "--porcelain", "-z"];
    let expected = f.git(&args)?.stdout;
    let actual = f.rgit(&args, 0)?.stdout;
    assert_eq!(
        String::from_utf8_lossy(&expected),
        String::from_utf8_lossy(&actual)
    );
    Ok(())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "expected UTF-8 fixture path".into())
}

// upstream=t2401 upstream=t2406
#[test]
fn worktree_lifecycle_matches_independent_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            shown(&Fixture::unborn(hash, backend)?)?;
            let mut f = Fixture::new(hash, backend)?;
            let linked = f.home.join("linked");
            let stale = f.home.join("stale");
            let parked = f.home.join("parked");
            f.rgit(&["worktree", "add", "--detach", text(&linked)?], 0)?;
            for path in [&stale, &parked] {
                f.git(&["worktree", "add", "-q", "--detach", text(path)?])?;
            }
            f.rgit(
                &[
                    "worktree",
                    "lock",
                    "--reason",
                    "\t offline backup\nparking for repairs\n",
                    text(&linked)?,
                ],
                0,
            )?;
            assert_eq!(
                fs::read(f.root.join(".git/worktrees/linked/locked"))?,
                b"\t offline backup\nparking for repairs\n"
            );
            f.rgit(&["worktree", "lock", text(&linked)?], 128)?;
            shown(&f)?;
            let porcelain = ["worktree", "list", "--porcelain"];
            assert_eq!(f.rgit(&porcelain, 0)?.stdout, f.git(&porcelain)?.stdout);
            let parent = f.home.join("parent");
            fs::create_dir(&parent)?;
            let renamed = parent.join("linked");
            f.rgit(
                &["worktree", "move", "-f", text(&linked)?, text(&parent)?],
                128,
            )?;
            f.rgit(
                &[
                    "worktree",
                    "move",
                    "-f",
                    "-f",
                    text(&linked)?,
                    text(&parent)?,
                ],
                0,
            )?;
            assert_eq!(fs::read(renamed.join("tracked"))?, b"tracked bytes\n");
            shown(&f)?;
            f.git(&["worktree", "unlock", text(&renamed)?])?;
            f.git(&["worktree", "lock", text(&renamed)?])?;
            f.rgit(&["worktree", "unlock", "linked"], 0)?;
            f.rgit(&["worktree", "unlock", text(&renamed)?], 128)?;
            f.rgit(&["worktree", "lock", text(&f.root)?], 128)?;
            let removable = f.home.join("removable");
            f.git(&["worktree", "add", "-q", "--detach", text(&removable)?])?;
            f.git(&[
                "worktree",
                "lock",
                "--reason",
                "remove explicitly",
                text(&removable)?,
            ])?;
            f.rgit(&["worktree", "remove", "-f", text(&removable)?], 128)?;
            assert!(removable.join(".git").is_file());
            f.rgit(&["worktree", "remove", "-f", "-f", text(&removable)?], 0)?;
            assert!(!removable.exists());
            shown(&f)?;

            let manual = f.home.join("manual");
            fs::rename(&renamed, &manual)?;
            f.rgit(&["worktree", "repair", text(&manual)?], 0)?;
            shown(&f)?;
            let admin = f.root.join(".git/worktrees");
            f.git(&["worktree", "lock", text(&parked)?])?;
            fs::remove_dir_all(&parked)?;
            fs::remove_dir_all(&stale)?;
            assert!(
                f.rgit(&["worktree", "prune", "-nv", "--expire=1.day.ago"], 0)?
                    .stdout
                    .is_empty()
            );
            let dry = f.rgit(&["worktree", "prune", "-nv", "--expire=now"], 0)?;
            let oracle = f.git(&["worktree", "prune", "-nv", "--expire=now"])?;
            assert_eq!(
                [dry.stdout, dry.stderr].concat(),
                [oracle.stdout, oracle.stderr].concat()
            );
            assert!(admin.join("stale").is_dir());
            f.rgit(&["worktree", "prune", "--expire=now"], 0)?;
            assert!(!admin.join("stale").exists());
            assert!(admin.join("parked/locked").is_file());
            assert!(manual.join(".git").is_file());

            let moved_main = f.home.join("moved-main");
            fs::rename(&f.root, &moved_main)?;
            f.root = moved_main;
            f.rgit(&["worktree", "repair"], 0)?;
            shown(&f)?;
            f.run("git", &manual, &["fsck", "--strict"], Some(0))?;
        }
    }
    Ok(())
}

#[test]
fn relative_worktree_links_support_non_move_lifecycle() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let f = Fixture::new(hash, backend)?;
            let linked = f.home.join("relative");
            let added = f.home.join("added");
            let moved = f.home.join("moved");
            let refused = f.home.join("refused");
            f.git(&["worktree", "add", "-q", "--detach", text(&linked)?])?;
            let admin = f.root.join(".git/worktrees/relative");

            f.git(&["config", "core.repositoryFormatVersion", "1"])?;
            f.git(&["config", "extensions.relativeWorktrees", "true"])?;
            fs::write(
                linked.join(".git"),
                b"gitdir: ../repo/.git/worktrees/relative\n",
            )?;
            fs::write(admin.join("gitdir"), b"../../../../relative/.git\n")?;

            let args = ["worktree", "list", "--porcelain"];
            let listed = f.rgit(&args, 0)?;
            let expected = f.git(&args)?;
            assert_eq!(listed.stdout, expected.stdout);
            let git_root = f
                .run(
                    "git",
                    &linked,
                    &["rev-parse", "--path-format=absolute", "--show-toplevel"],
                    Some(0),
                )?
                .stdout;
            let git_root = git_root.trim_ascii_end();
            assert!(
                listed
                    .stdout
                    .split(|byte| *byte == b'\n')
                    .any(|line| line.strip_prefix(b"worktree ") == Some(git_root))
            );
            shown(&f)?;
            f.rgit(&["worktree", "lock", text(&linked)?], 0)?;
            f.rgit(&["worktree", "unlock", text(&linked)?], 0)?;
            f.rgit(
                &["worktree", "add", "-b", "relative-added", text(&added)?],
                0,
            )?;
            f.run("git", &added, &["fsck", "--strict"], Some(0))?;

            fs::rename(&linked, &moved)?;
            f.rgit(&["worktree", "repair", text(&moved)?], 0)?;
            f.run("git", &moved, &["fsck", "--strict"], Some(0))?;
            f.rgit(&["worktree", "move", text(&moved)?, text(&refused)?], 128)?;
            assert!(moved.is_dir());
            assert!(!refused.exists());

            fs::remove_dir_all(&moved)?;
            f.rgit(&["worktree", "prune", "--expire=now"], 0)?;
            assert!(!admin.exists());
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn signed_objects_and_worktrees_recover_at_publication_cuts() -> Result {
    if !working_ssh_keygen() {
        eprintln!("SKIP: ssh-keygen is unavailable");
        return Ok(());
    }
    for hash in HASHES {
        for backend in BACKENDS {
            let f = Fixture::new(hash, backend)?;
            f.ssh("ed25519", &[])?;
            let head = f.git(&["rev-parse", "HEAD"])?.stdout;
            let run = |cut: &str, args: &[&str]| -> Result {
                let mut command = f.command(env!("CARGO_BIN_EXE_rgit"), &f.root);
                command
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .args(args);
                let result = run_within(&mut command, lifecycle_support::proc::DEADLINE)?;
                assert_eq!(
                    result.status.code(),
                    Some(128),
                    "{cut}: {}",
                    describe(&result)
                );
                assert!(
                    String::from_utf8_lossy(&result.stderr).contains(cut),
                    "{}",
                    describe(&result)
                );
                Ok(())
            };
            run(
                "commit.objects-written",
                &["commit", "-S", "--allow-empty", "-m", "interrupted"],
            )?;
            assert_eq!(f.git(&["rev-parse", "HEAD"])?.stdout, head);
            run(
                "tag.before-publish",
                &["tag", "-s", "-m", "interrupted", "interrupted"],
            )?;
            assert!(f.git(&["tag", "--list"])?.stdout.is_empty());
            let linked = f.home.join("linked");
            let moved = f.home.join("moved");
            f.git(&["worktree", "add", "-q", "--detach", text(&linked)?])?;
            let admin = f.root.join(".git/worktrees/linked");
            let marker = admin.join("locked");
            run(
                "worktree.before-lock",
                &["worktree", "lock", text(&linked)?],
            )?;
            assert!(!marker.exists());
            f.rgit(&["worktree", "lock", text(&linked)?], 0)?;
            run(
                "worktree.before-unlock",
                &["worktree", "unlock", text(&linked)?],
            )?;
            assert!(marker.exists());
            run(
                "worktree.after-unlock",
                &["worktree", "unlock", text(&linked)?],
            )?;
            assert!(!marker.exists());
            run(
                "worktree.before-move",
                &["worktree", "move", text(&linked)?, text(&moved)?],
            )?;
            assert!(linked.is_dir());
            assert!(!moved.exists());
            run(
                "worktree.after-move",
                &["worktree", "move", text(&linked)?, text(&moved)?],
            )?;
            assert!(!linked.exists());
            assert!(moved.join(".git").is_file());
            run(
                "worktree.before-repair",
                &["worktree", "repair", text(&moved)?],
            )?;
            f.rgit(&["worktree", "repair", text(&moved)?], 0)?;
            let repaired_gitfile = fs::read(moved.join(".git"))?;
            let repairable = f.home.join("missing/worktrees/linked");
            fs::write(
                moved.join(".git"),
                format!("gitdir: {}\n", text(&repairable)?),
            )?;
            run(
                "worktree.after-repair-gitfile",
                &["worktree", "repair", text(&moved)?],
            )?;
            assert_eq!(fs::read(moved.join(".git"))?, repaired_gitfile);
            f.rgit(&["worktree", "repair", text(&moved)?], 0)?;
            shown(&f)?;
            let removable = f.home.join("removable");
            f.git(&["worktree", "add", "-q", "--detach", text(&removable)?])?;
            f.rgit(
                &[
                    "worktree",
                    "lock",
                    "--reason",
                    "retain on error",
                    text(&removable)?,
                ],
                0,
            )?;
            let remove = ["worktree", "remove", "-f", "-f", text(&removable)?];
            run("worktree.before-remove", &remove)?;
            assert_eq!(
                fs::read(f.root.join(".git/worktrees/removable/locked"))?,
                b"retain on error\n"
            );
            assert_eq!(fs::read(removable.join("tracked"))?, b"tracked bytes\n");
            f.rgit(&remove, 0)?;
            assert!(!removable.exists());
            fs::remove_dir_all(&moved)?;
            run("worktree.before-prune", &["worktree", "prune"])?;
            assert!(admin.is_dir());
            let foreign = admin.join("foreign.lock");
            fs::write(&foreign, b"foreign lock")?;
            f.rgit(&["worktree", "prune"], 128)?;
            assert_eq!(fs::read(&foreign)?, b"foreign lock");
            fs::remove_file(&foreign)?;
            run("worktree.after-prune", &["worktree", "prune"])?;
            assert!(!admin.exists());
            f.rgit(&["worktree", "prune"], 0)?;
            f.git(&["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_mapped(
    f: &Fixture,
    path: &Path,
    phase: &str,
    commands: &[&[&str]],
) -> Result<Option<String>> {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    let mut mapper = f.command("python3", &f.root);
    mapper.args(["-I", text(&helper)?, text(path)?, phase]);
    for command in commands {
        mapper.arg("::command::").args(*command);
    }
    let output = run_within(&mut mapper, std::time::Duration::from_secs(120))?;
    assert!(output.status.success(), "{}", describe(&output));
    let records = String::from_utf8(output.stdout)?;
    if records.starts_with("STATUS SKIP") {
        eprintln!("{}", records.trim());
        return Ok(None);
    }
    assert!(records.starts_with("STATUS PASS APFS"), "{records}");
    let results: Vec<_> = records
        .lines()
        .filter(|line| line.starts_with("RESULT "))
        .collect();
    assert_eq!(results.len(), commands.len(), "{records}");
    assert!(
        results.iter().all(|result| result.starts_with("RESULT 0 ")),
        "{records}"
    );
    Ok(Some(
        records
            .lines()
            .nth(1)
            .ok_or("missing mapping stat evidence")?
            .to_owned(),
    ))
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_live_and_final_unmap_signed_objects_and_worktree_lifecycle() -> Result {
    use std::time::{Duration, SystemTime};

    if !working_ssh_keygen() {
        eprintln!("SKIP: ssh-keygen is unavailable");
        return Ok(());
    }
    let binary = env!("CARGO_BIN_EXE_rgit");
    let backdate = |path: &Path| -> Result {
        fs::File::options()
            .write(true)
            .open(path.join("mapped"))?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
        Ok(())
    };
    for phase in ["live", "final-unmap"] {
        for hash in HASHES {
            for backend in BACKENDS {
                let f = Fixture::new(hash, backend)?;
                f.ssh("ed25519", &[])?;
                fs::write(f.root.join("mapped"), vec![b'A'; 8192])?;
                backdate(&f.root)?;
                f.git(&["add", "mapped"])?;
                f.git(&["commit", "-qm", "mapping baseline"])?;
                let main = text(&f.root)?;
                let sign: &[&[&str]] = &[
                    &[binary, "-C", main, "add", "mapped"],
                    &[binary, "-C", main, "commit", "-S", "-m", "mapped signature"],
                    &[
                        binary,
                        "-C",
                        main,
                        "tag",
                        "-s",
                        "-m",
                        "mapped signature",
                        "mapped",
                    ],
                ];
                let Some(sign_stat) = run_mapped(&f, &f.root, phase, sign)? else {
                    return Ok(());
                };
                verified(&f.git(&["verify-commit", "HEAD"])?)?;
                verified(&f.git(&["verify-tag", "mapped"])?)?;
                assert_eq!(
                    f.git(&["show", "HEAD:mapped"])?.stdout,
                    vec![b'A' ^ 1; 8192]
                );

                let linked = f.home.join("linked");
                let moved = f.home.join("moved");
                let repaired = f.home.join("repaired");
                let stale = f.home.join("stale");
                for path in [&linked, &stale] {
                    f.git(&["worktree", "add", "-q", "--detach", text(path)?, "HEAD^"])?;
                }
                fs::remove_dir_all(stale)?;
                backdate(&linked)?;
                let (linked_path, moved_path, repaired_path) =
                    (text(&linked)?, text(&moved)?, text(&repaired)?);
                let lifecycle: &[&[&str]] = &[
                    &[
                        binary,
                        "-C",
                        main,
                        "worktree",
                        "lock",
                        "--reason",
                        "APFS",
                        linked_path,
                    ],
                    &[binary, "-C", main, "worktree", "unlock", linked_path],
                    &[
                        binary,
                        "-C",
                        main,
                        "worktree",
                        "move",
                        linked_path,
                        moved_path,
                    ],
                    &[
                        "python3",
                        "-c",
                        "import os,sys; os.rename(*sys.argv[1:])",
                        moved_path,
                        repaired_path,
                    ],
                    &[binary, "-C", main, "worktree", "repair", repaired_path],
                    &[binary, "-C", main, "worktree", "prune", "--expire=now"],
                ];
                let link_stat =
                    run_mapped(&f, &linked, phase, lifecycle)?.ok_or("linked fixture left APFS")?;
                assert_eq!(fs::read(repaired.join("mapped"))?, vec![b'A' ^ 1; 8192]);
                assert_eq!(
                    f.run("git", &repaired, &["show", "HEAD:mapped"], Some(0))?
                        .stdout,
                    vec![b'A'; 8192]
                );
                assert!(!f.root.join(".git/worktrees/stale").exists());
                assert!(!f.root.join(".git/worktrees/linked/locked").exists());
                shown(&f)?;
                f.git(&["fsck", "--strict"])?;
                eprintln!("APFS {phase} {hash} {backend} signed object: {sign_stat}");
                eprintln!("APFS {phase} {hash} {backend} linked worktree: {link_stat}");
            }
        }
    }
    Ok(())
}
