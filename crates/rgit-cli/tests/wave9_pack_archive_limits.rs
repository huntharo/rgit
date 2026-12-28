//! Black-box pack closure and interchange format oracles.
use crate::support::{Result, fixture, git, git_command, in_process, rgit, same};
use std::{collections::BTreeSet, fs, process::Command};

#[test]
fn overlapping_tips_ranges_and_reused_deltas_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        fs::create_dir(root.join("dir"))?;
        for i in 0..6 {
            let text = format!("{}revision {i}\n", "common line\n".repeat(1024));
            fs::write(root.join("dir/version"), text)?;
            git(root, &["add", "dir"])?;
            git(root, &["commit", "-m", "change"])?;
        }
        git(root, &["repack", "-ad"])?;
        for revisions in [
            &["HEAD", "HEAD~2", "HEAD", "v1"][..],
            &["HEAD", "^HEAD~3", "^HEAD~5"],
            &["HEAD~2..HEAD"],
        ] {
            let mut list = vec!["rev-list", "--objects", "--no-object-names"];
            list.extend_from_slice(revisions);
            let expected = String::from_utf8(git(root, &list)?.stdout)?;
            let input = revisions.join("\n");
            fs::write(root.join("tips"), &input)?;
            let reference = git_command(root)
                .args(["pack-objects", "--revs", "--quiet", "oracle"])
                .stdin(fs::File::open(root.join("tips"))?)
                .output()?;
            assert!(reference.status.success(), "{reference:?}");
            let path = format!(
                "oracle-{}.idx",
                std::str::from_utf8(&reference.stdout)?.trim()
            );
            same(root, &["verify-pack", "-v", &path])?;
            let oracle = String::from_utf8(git(root, &["verify-pack", "-v", &path])?.stdout)?;
            let objects = |text: &str| -> BTreeSet<String> {
                text.lines()
                    .filter_map(|line| line.split_ascii_whitespace().next())
                    .filter(|word| word.len() == if hash == "sha1" { 40 } else { 64 })
                    .map(str::to_owned)
                    .collect()
            };
            let want = objects(&oracle);
            assert_eq!(want, expected.lines().map(str::to_owned).collect());
            for delta in ["--delta-base-offset", "--no-use-bitmap-index"] {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
                cmd.current_dir(root).args([
                    "pack-objects",
                    "--revs",
                    delta,
                    "--index-version=2,20",
                    "local",
                ]);
                let output = in_process(&cmd, input.as_bytes())?;
                assert!(output.status.success(), "{output:?}");
                let name = format!("local-{}.idx", std::str::from_utf8(&output.stdout)?.trim());
                let args = ["verify-pack", "-v", &name];
                same(root, &args)?;
                let report = String::from_utf8(git(root, &args)?.stdout)?;
                assert_eq!(objects(&report), want);
                if revisions[0] == "HEAD" && revisions.contains(&"v1") {
                    assert!(report.contains("chain length"), "{report}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn archives_match_git_on_both_sinks_and_preserve_failed_output() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        fs::write(
            root.join(".gitattributes"),
            b"ignored export-ignore\nversion export-subst\n",
        )?;
        fs::write(root.join("ignored"), b"not in the export")?;
        fs::write(root.join("version"), b"$Format:%h$\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "attributes"])?;
        git(root, &["config", "tar.umask", "0027"])?;
        let long = format!("--prefix={}/", "z".repeat(110));
        same(root, &["archive", "--format=tar", &long, "HEAD"])?;
        for format in ["--format=tar", "--format=zip"] {
            let args = ["archive", format, "--prefix=src/", "HEAD"];
            // The DOS wall clock field in Git ZIP files depends on local time.
            // rgit consistently writes UTC, so run the reference in UTC.
            let expected = git_command(root).env("TZ", "UTC").args(args).output()?;
            assert!(expected.status.success(), "{expected:?}");
            let oracle = expected.stdout;
            let actual = rgit(root, &args)?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, oracle, "{hash} {format}");
            let result = rgit(
                root,
                &["archive", format, "--prefix=src/", "-o", "export", "HEAD"],
            )?;
            assert!(
                result.status.success() && result.stdout.is_empty(),
                "{result:?}"
            );
            assert_eq!(fs::read(root.join("export"))?, oracle);
            let bad = rgit(
                root,
                &["archive", format, "-o", "export", "HEAD", "missing"],
            )?;
            assert!(!bad.status.success());
            assert_eq!(fs::read(root.join("export"))?, oracle);
            assert!(!root.join("export.lock").exists());
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn archive_output_crashes_publish_only_complete_files() -> Result {
    use crate::lifecycle_support::crash::crash;
    let dir = fixture("sha256")?;
    let root = dir.path();
    for format in ["tar", "tar.gz", "zip"] {
        let option = format!("--format={format}");
        let complete = rgit(root, &["archive", &option, "HEAD"])?;
        assert!(complete.status.success() && !complete.stdout.is_empty());
        let output = root.join("out");
        let lock = root.join("out.lock");
        let args = ["archive", &option, "-o", "out", "HEAD"];
        for cut in ["lock.acquired", "lock.before-rename", "lock.after-rename"] {
            fs::write(&output, b"old")?;
            crash(root, &args, cut)?;
            if cut == "lock.after-rename" {
                assert_eq!(fs::read(&output)?, complete.stdout);
                assert!(!lock.exists());
            } else {
                assert_eq!(fs::read(&output)?, b"old");
                let held = fs::read(&lock)?;
                assert!(!rgit(root, &args)?.status.success());
                assert_eq!(fs::read(&lock)?, held);
                assert_eq!(fs::read(&output)?, b"old");
                fs::remove_file(&lock)?;
                assert!(rgit(root, &args)?.status.success());
                assert_eq!(fs::read(&output)?, complete.stdout);
            }
        }
    }
    Ok(())
}
