//! Cross-backend bundle and archive interchange with independent readers.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;
use crate::wave6_support;

use std::{fs, path::Path, process::Command};

use support::{Result, git, same};
use wave6_support::{Driver, init, run, success};

#[test]
fn full_and_incremental_bundles_interoperate_on_every_layout() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let source = tempfile::tempdir()?;
            let root = source.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["branch", "baseline"])?;
            let data = (0..150)
                .map(|n| format!("record {n:03}\n"))
                .collect::<String>();
            fs::write(root.join("tracked"), &data)?;
            git(root, &["commit", "-qam", "tip"])?;
            git(root, &["tag", "-am", "annotated", "v1"])?;
            let expected = git(root, &["rev-parse", "HEAD"])?.stdout;
            for (maker, reader) in [(Driver::Git, Driver::Rgit), (Driver::Rgit, Driver::Git)] {
                let destination = tempfile::tempdir()?;
                init(destination.path(), hash, backend)?;
                for incremental in [true, false] {
                    let bundle = destination.path().join("fixture.bundle");
                    let file = bundle.to_str().ok_or("bundle path must be UTF-8")?;
                    let args = if incremental {
                        &["bundle", "create", file, "main", "^baseline"][..]
                    } else {
                        &["bundle", "create", file, "--all"][..]
                    };
                    success(maker, root, args, b"")?;
                    let bytes = fs::read(&bundle)?;
                    let signature = if hash == "sha1" {
                        b"# v2 git bundle\n"
                    } else {
                        b"# v3 git bundle\n"
                    };
                    assert!(bytes.starts_with(signature), "{hash}/{backend} {maker:?}");
                    let before = git(destination.path(), &["show-ref"])?.stdout;
                    success(
                        reader,
                        destination.path(),
                        &["bundle", "unbundle", file],
                        b"",
                    )?;
                    assert_eq!(git(destination.path(), &["show-ref"])?.stdout, before);
                    assert_eq!(
                        git(
                            destination.path(),
                            &[
                                "cat-file",
                                "-p",
                                &format!("{}:tracked", std::str::from_utf8(&expected)?.trim_end())
                            ]
                        )?
                        .stdout,
                        data.as_bytes()
                    );
                    git(destination.path(), &["fsck", "--strict"])?;
                }
            }
        }
    }
    Ok(())
}

fn tar(file: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = Command::new("tar").args(args).arg(file).output()?;
    assert!(result.status.success(), "{args:?}: {result:?}");
    Ok(result.stdout)
}

#[test]
fn ustar_and_pax_archives_interoperate_on_every_layout() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let long = format!("dir/{}", "p".repeat(128));
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join(&long), b"long path\n")?;
            git(root, &["add", "dir"])?;
            let oid = success(
                Driver::Git,
                root,
                &["hash-object", "-w", "--stdin"],
                long.as_bytes(),
            )?;
            git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("120000,{},link", std::str::from_utf8(&oid)?.trim_end()),
                ],
            )?;
            git(root, &["commit", "-qm", "archive fixture"])?;
            let out = tempfile::tempdir()?;
            for format in ["tar", "tar.gz"] {
                let paths = [out.path().join("oracle"), out.path().join("actual")];
                for (driver, file) in [(Driver::Git, &paths[0]), (Driver::Rgit, &paths[1])] {
                    let file = file.to_str().ok_or("archive path must be UTF-8")?;
                    success(
                        driver,
                        root,
                        &[
                            "archive",
                            &format!("--format={format}"),
                            "--prefix=export/",
                            "-o",
                            file,
                            "HEAD",
                        ],
                        b"",
                    )?;
                }
                assert_eq!(tar(&paths[0], &["-tf"])?, tar(&paths[1], &["-tf"])?);
                for file in &paths {
                    let verbose = String::from_utf8(tar(file, &["-tvf"])?)?;
                    assert!(
                        verbose.contains(&format!("export/link -> {long}")),
                        "{verbose}"
                    );
                    let output = Command::new("tar")
                        .arg("-xOf")
                        .arg(file)
                        .arg(format!("export/{long}"))
                        .output()?;
                    assert!(output.status.success(), "{output:?}");
                    assert_eq!(output.stdout, b"long path\n");
                }
            }
            // The committed rename is shared by name-status and porcelain v2.
            git(root, &["mv", &long, "new name"])?;
            for args in [
                &["diff", "--cached", "-M", "--name-status", "-z"][..],
                &["status", "--porcelain=v2", "--branch", "-z"],
            ] {
                same(root, args)?;
            }
            assert!(
                run(Driver::Rgit, root, &["archive", "HEAD", "missing"], b"")?
                    .stdout
                    .is_empty()
            );
        }
    }
    Ok(())
}
