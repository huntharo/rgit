//! Wave 24 Lane 4 (`PWR-1331` / `W24-D`) CLI byte-for-byte parity tests
//! against black-box C Git across SHA-1 and SHA-256 covering `blame -w`
//! with `--ignore-revs-file`, `--ignore-rev`, `--no-ignore-revs-file`,
//! `blame.ignoreRevsFile`, `blame.markIgnoredLines`, `blame.markUnblamableLines`,
//! porcelain layouts, and PR #301 missing-path error parity.

use std::fs;

use crate::support::{Result, fixture, git, rgit, same_subprocess};

#[test]
fn blame_ignore_revs_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();

        let base = concat!(
            "{\n",
            "  alpha = callPackage ../pkgs/alpha/package.nix { };\n",
            "  beta = callPackage ../pkgs/beta/package.nix { };\n",
            "  gamma = callPackage ../pkgs/gamma/package.nix { extra = 1; };\n",
            "  delta = callPackage ../pkgs/delta/package.nix { inherit stdenv fetchFromGitHub; };\n",
            "}\n",
        );
        fs::write(root.join("packages.nix"), base)?;
        git(root, &["add", "packages.nix"])?;
        git(root, &["commit", "-qm", "initial packages"])?;

        let edited = base.replace("extra = 1;", "extra = 2;");
        fs::write(root.join("packages.nix"), edited)?;
        git(root, &["commit", "-qam", "bump gamma"])?;

        // Ignored formatting commit exercising Pass 1 certainty DFS, Pass 2
        // whole-file rescue, and unblamable short insertion.
        let reformatted = concat!(
            "{\n",
            "  # fmt\n",
            "  moved_delta = callPackage ../pkgs/delta/package.nix { inherit stdenv fetchFromGitHub; };\n",
            "    alpha =\n",
            "      callPackage ../pkgs/alpha/package.nix {};\n",
            "    gamma = callPackage ../pkgs/gamma/package.nix { extra = 2; };\n",
            "    beta = callPackage ../pkgs/beta/package.nix {};\n",
            "}\n",
        );
        fs::write(root.join("packages.nix"), reformatted)?;
        git(root, &["commit", "-qam", "mass treefmt"])?;
        let ign_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_string();

        // Add unrelated commits (no commit-graph) and write `.git-blame-ignore-revs`.
        fs::write(
            root.join(".git-blame-ignore-revs"),
            format!("# Wave 24 ignore list\n{ign_oid}\n"),
        )?;
        git(root, &["add", ".git-blame-ignore-revs"])?;
        git(root, &["commit", "-qm", "add ignore revs file"])?;
        git(root, &["repack", "-adq"])?;

        for args in [
            vec![
                "blame",
                "-w",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "blame",
                "-w",
                "--no-ignore-revs-file",
                "--ignore-rev",
                &ign_oid,
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "blame",
                "-w",
                "-p",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "blame",
                "-w",
                "--line-porcelain",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "-c",
                "blame.markIgnoredLines=true",
                "-c",
                "blame.markUnblamableLines=true",
                "blame",
                "-w",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "-c",
                "blame.markIgnoredLines=true",
                "-c",
                "blame.markUnblamableLines=true",
                "blame",
                "-w",
                "-p",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "-c",
                "blame.ignoreRevsFile=.git-blame-ignore-revs",
                "blame",
                "-w",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "-c",
                "blame.ignoreRevsFile=.git-blame-ignore-revs",
                "blame",
                "-w",
                "--no-ignore-revs-file",
                "HEAD",
                "--",
                "packages.nix",
            ],
            vec![
                "-c",
                "blame.ignoreRevsFile=.git-blame-ignore-revs",
                "blame",
                "-w",
                "--ignore-revs-file=",
                "HEAD",
                "--",
                "packages.nix",
            ],
        ] {
            same_subprocess(root, &args)?;
        }

        // Preserve PR #301 missing-path error parity under `--ignore-revs-file`.
        let out = rgit(
            root,
            &[
                "blame",
                "-w",
                "--ignore-revs-file=.git-blame-ignore-revs",
                "HEAD",
                "--",
                "does-not-exist.nix",
            ],
        )?;
        assert_eq!(
            out.status.code(),
            Some(128),
            "{hash}: missing path must exit 128"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("no such path 'does-not-exist.nix' in HEAD"),
            "{hash}: unexpected missing-path stderr: {stderr}"
        );
    }
    Ok(())
}
