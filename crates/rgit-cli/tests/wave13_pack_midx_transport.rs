use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::Path};

fn write_object(root: &Path, kind: &str, data: &[u8]) -> Result<String> {
    fs::write(root.join("object.raw"), data)?;
    let out = git(root, &["hash-object", "-w", "-t", kind, "object.raw"])?;
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[test]
fn export_extra_headers_and_signed_tags() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
        let mut tip = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let who = "Test <test@example.invalid> 1700000000 +0000";
        for header in [
            "gpgsig -----BEGIN PGP SIGNATURE-----\n \n fixture\n -----END PGP SIGNATURE-----",
            "gpgsig-sha256 signed\n continuation",
            "mergetag object abc\n tag v1\n \n nested\nx-extension ignored\n author fake",
            "encoding ISO-8859-1\nx-extra ignored",
        ] {
            let mut data = format!(
                "tree {}\nparent {}\nauthor {who}\ncommitter {who}\n{header}\n\n",
                tree.trim(),
                tip.trim()
            )
            .into_bytes();
            data.extend_from_slice(if header.starts_with("encoding") {
                b"caf\xe9\n"
            } else {
                b"test\n"
            });
            tip = write_object(root, "commit", &data)?;
            git(root, &["update-ref", "HEAD", &tip])?;
            if !header.starts_with("encoding") {
                same(root, &["fast-export", "other..HEAD"])?;
            }
        }
        for flag in ["--reencode=no", "--reencode=yes", "--reencode=abort"] {
            same(root, &["fast-export", flag, "other..HEAD"])?;
        }
        let side = write_object(
            root,
            "commit",
            format!(
                "tree {}\nauthor {who}\ncommitter {who}\n\nside\n",
                tree.trim()
            )
            .as_bytes(),
        )?;
        let merge = write_object(root, "commit", format!(
            "tree {}\nparent {tip}\nparent {side}\nauthor {who}\ncommitter {who}\nmergetag object {side}\n type commit\n \n note\n\nmerge\n", tree.trim()
        ).as_bytes())?;
        git(root, &["update-ref", "HEAD", &merge])?;
        same(root, &["fast-export", "HEAD~1..HEAD"])?;
        let data = format!(
            "object {tip}\ntype commit\ntag signed\ntagger {who}\n\nmsg\n-----BEGIN PGP SIGNATURE-----\nfixture\n-----END PGP SIGNATURE-----\n"
        );
        let tag = write_object(root, "tag", data.as_bytes())?;
        git(root, &["update-ref", "refs/tags/signed", &tag])?;
        for mode in ["abort", "strip", "verbatim", "warn-strip", "warn-verbatim"] {
            let flag = format!("--signed-tags={mode}");
            let args = ["fast-export", "--reencode=no", &flag, "signed"];
            let oracle = git_command(root).args(args).output()?;
            let actual = rgit(root, &args)?;
            assert_eq!(actual.status.success(), oracle.status.success(), "{mode}");
            assert_eq!(actual.stdout, oracle.stdout, "{mode}");
            assert_eq!(actual.stderr, oracle.stderr, "{mode}");
        }
    }
    Ok(())
}

#[test]
fn receive_visibility_precedes_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let oracle = root.join("control.git");
        let native = root.join("native.git");
        for name in ["control.git", "native.git"] {
            git(root, &["clone", "-q", "--bare", ".", name])?;
            let dst = root.join(name);
            git(&dst, &["update-ref", "refs/heads/private/existing", "HEAD"])?;
            git(
                &dst,
                &[
                    "config",
                    "--add",
                    "transfer.hideRefs",
                    "refs/heads/private/",
                ],
            )?;
            git(
                &dst,
                &[
                    "config",
                    "--add",
                    "receive.hideRefs",
                    "!^refs/heads/private/open/",
                ],
            )?;
            git(
                &dst,
                &[
                    "config",
                    "--add",
                    "receive.hideRefs",
                    "^refs/heads/private/open/closed",
                ],
            )?;
        }
        git(root, &["commit", "--allow-empty", "-m", "next"])?;
        for specs in [
            &["HEAD:refs/heads/private/open/ok"][..],
            &["HEAD:refs/heads/private/open/closed/x"],
            &["HEAD:refs/heads/private-sibling"],
            &["+HEAD:refs/heads/private/existing"],
            &[":refs/heads/private/existing"],
            &["HEAD:refs/heads/private/new", "HEAD:refs/heads/public"],
        ] {
            let mut args = vec!["push", "-q", "control.git"];
            args.extend_from_slice(specs);
            let expected = git_command(root).args(&args).output()?;
            args[2] = "native.git";
            let actual = rgit(root, &args)?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{args:?} {actual:?}"
            );
            assert_eq!(
                git(&native, &["show-ref"])?.stdout,
                git(&oracle, &["show-ref"])?.stdout,
                "{args:?}"
            );
        }
        let advertisement = rgit(root, &["receive-pack", "--advertise-refs", "native.git"])?;
        assert!(advertisement.status.success(), "{advertisement:?}");
        let refs = String::from_utf8_lossy(&advertisement.stdout);
        assert!(refs.contains("refs/heads/private/open/ok"), "{refs}");
        assert!(!refs.contains("refs/heads/private/existing"), "{refs}");
        // Bypass advertisement and ask the receiver to delete a known ref.
        let id =
            String::from_utf8(git(&native, &["rev-parse", "refs/heads/private/existing"])?.stdout)?;
        let id = id.trim();
        let request = format!(
            "{id} {} refs/heads/private/existing\0report-status object-format={hash}\n",
            "0".repeat(id.len())
        );
        let wire = format!("{:04x}{request}0000", request.len() + 4);
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        command
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .args(["receive-pack", "--stateless-rpc", "native.git"]);
        let report = crate::support::run_rgit_or_spawn(&mut command, wire.as_bytes())?;
        assert!(
            String::from_utf8_lossy(&report.stdout).contains("deny deleting a hidden ref"),
            "{report:?}"
        );
        assert_eq!(
            git(&native, &["show-ref"])?.stdout,
            git(&oracle, &["show-ref"])?.stdout
        );
        let restricted = rgit(
            root,
            &[
                "-c",
                "receive.hideRefs=refs/heads/private/open",
                "receive-pack",
                "--advertise-refs",
                "native.git",
            ],
        )?;
        assert!(restricted.status.success(), "{restricted:?}");
        assert!(
            !String::from_utf8_lossy(&restricted.stdout).contains("refs/heads/private/open/ok")
        );
        let before = git(&native, &["show-ref"])?.stdout;
        let output = rgit(
            root,
            &[
                "push",
                "--atomic",
                "native.git",
                "HEAD:refs/heads/visible",
                "HEAD:refs/heads/private/no",
            ],
        )?;
        assert!(!output.status.success());
        assert_eq!(git(&native, &["show-ref"])?.stdout, before);
        git(&native, &["config", "receive.denyDeletes", "true"])?;
        assert!(
            !rgit(root, &["push", "native.git", "HEAD:refs/heads/test"])?
                .status
                .success()
        );
        assert_eq!(git(&native, &["show-ref"])?.stdout, before);
    }
    Ok(())
}

#[test]
fn clone_borrows_only_a_complete_alternate() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        git(root, &["repack", "-adb"])?;
        let clone = rgit(
            root,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--reference",
                ".",
                ".",
                "copy",
            ],
        )?;
        assert!(clone.status.success(), "{clone:?}");
        let copy = root.join("copy");
        git(&copy, &["fsck", "--strict"])?;
        assert_eq!(fs::read_dir(copy.join(".git/objects/pack"))?.count(), 0);
        assert!(copy.join(".git/objects/info/alternates").exists());
        fs::write(root.join("file.txt"), "another revision")?;
        git(root, &["commit", "-am", "changed"])?;
        let oid = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?;
        let oid = oid.trim();
        let loose = Path::new(".git/objects").join(&oid[..2]).join(&oid[2..]);
        git(
            root,
            &[
                "clone",
                "-q",
                "--no-hardlinks",
                "--no-checkout",
                ".",
                "partial",
            ],
        )?;
        fs::remove_file(root.join("partial").join(&loose))?;
        let transferred = rgit(
            root,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--reference",
                "partial",
                ".",
                "filled",
            ],
        )?;
        assert!(transferred.status.success(), "{transferred:?}");
        let filled = root.join("filled");
        git(&filled, &["fsck", "--strict"])?;
        // Without any alternate, the missing blob must still be readable.
        fs::remove_file(filled.join(".git/objects/info/alternates"))?;
        assert_eq!(
            git(&filled, &["cat-file", "blob", oid])?.stdout,
            b"another revision"
        );
        fs::remove_file(root.join(loose))?;
        let failed = rgit(
            root,
            &[
                "clone",
                "--no-checkout",
                "--reference",
                ".",
                ".",
                "incomplete",
            ],
        )?;
        assert!(!failed.status.success(), "{failed:?}");
        assert!(!root.join("incomplete").exists());
    }
    Ok(())
}

#[test]
fn export_assigns_blob_marks_before_ordering_prefix_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        for name in ["a", "a-", "ab", "abc", "abd", "b"] {
            fs::write(root.join(name), name)?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "prefixes"])?;
        same(root, &["fast-export", "main"])?;
    }
    Ok(())
}

#[test]
fn exported_ranges_roundtrip_surviving_parents_and_independent_roots() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        git(root, &["branch", "base"])?;
        fs::write(root.join("left"), "left")?;
        git(root, &["add", "left"])?;
        git(root, &["commit", "-qm", "left"])?;
        git(root, &["checkout", "-qb", "side", "base"])?;
        fs::write(root.join("side"), "side")?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-qm", "right"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["merge", "-s", "ours", "-m", "merge", "side"])?;
        for (range, count) in [("main^1..main", 1), ("base..main", 2)] {
            let stream = rgit(root, &["fast-export", range])?;
            assert!(stream.status.success(), "{stream:?}");
            let dest = tempfile::tempdir()?;
            let copy = dest.path();
            git(copy, &["init", "-qb", "main", "--object-format", hash])?;
            fs::write(copy.join("stream"), stream.stdout)?;
            let imported = git_command(copy)
                .args(["fast-import", "--quiet"])
                .stdin(fs::File::open(copy.join("stream"))?)
                .output()?;
            assert!(imported.status.success(), "{imported:?}");
            assert_eq!(
                git(copy, &["rev-parse", "main^{tree}"])?.stdout,
                git(root, &["rev-parse", "main^{tree}"])?.stdout
            );
            let parents =
                String::from_utf8(git(copy, &["show", "-s", "--format=%P", "main"])?.stdout)?;
            assert_eq!(parents.split_whitespace().count(), count);
            for (i, parent) in parents.split_whitespace().enumerate() {
                assert_eq!(
                    git(copy, &["show", "-s", "--format=%P", parent])?.stdout,
                    b"\n"
                );
                let source = if count == 2 && i == 0 {
                    "main^1^{tree}"
                } else {
                    "side^{tree}"
                };
                assert_eq!(
                    git(copy, &["rev-parse", &format!("{parent}^{{tree}}")])?.stdout,
                    git(root, &["rev-parse", source])?.stdout
                );
            }
        }
        for mode in ["--cc", "-c", "--remerge-diff"] {
            for flag in ["--shortstat", "--summary"] {
                let out = rgit(root, &["diff-tree", mode, flag, "HEAD"])?;
                assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
            }
        }
    }
    Ok(())
}
