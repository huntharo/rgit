//! Independent fixtures compared with the installed Git.
use crate::support::{Result, git, same};
use std::{fs, path::Path};

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn patch_mail_and_diff_use_the_selected_attribute_source() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        fs::write(
            root.join(".gitattributes"),
            "*.c diff=cpp\n*.rs diff=rust\n*.dts diff=dts\n",
        )?;
        for value in ["old", "new"] {
            for (file, prefix) in [
                ("test.c", "int handle(void)\n{\nout_drop:"),
                ("test.rs", "pub(crate) fn run() {\n    mod __module_init {{"),
                ("test.dts", "root {\n\tdevice@100 {"),
            ] {
                fs::write(
                    root.join(file),
                    format!("{prefix}\n\t// 1\n\t// 2\n\t// 3\n\t// 4\n\t{value};\n}}\n"),
                )?;
            }
            commit(root, value)?;
        }
        same(root, &["format-patch", "-1", "--stdout", "--no-signature"])?;
        same(
            root,
            &[
                "-c",
                "diff.cpp.xfuncname=^out_drop:",
                "format-patch",
                "-1",
                "--stdout",
                "--signature=Test",
            ],
        )?;
        let bare = tempfile::tempdir()?;
        git(
            root,
            &[
                "clone",
                "-q",
                "--bare",
                ".",
                bare.path().to_str().ok_or("path")?,
            ],
        )?;
        for option in ["-U3", "-U0", "-w", "-b", "--minimal"] {
            same(root, &["diff", option, "HEAD^", "HEAD"])?;
            same(
                bare.path(),
                &["-c", "attr.tree=HEAD", "diff", option, "HEAD^", "HEAD"],
            )?;
        }
    }
    Ok(())
}
