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

#[test]
fn word_diff_tracks_each_file_driver_and_preserves_deleted_whitespace() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(
        root.join(".gitattributes"),
        "*.c diff=cpp\n*.rs diff=rust\n*.dts diff=dts\n",
    )?;
    for (old, new, file) in [
        (
            "\t\tunsigned long period = (clock / hz);\n\nkeep\n\tdev->len = (short)period;\n",
            "keep\n\tdev->len = clamp(clock / hz,\n\t\t min, MAX);\n",
            "a b.c",
        ),
        ("\tfn(a);\n", "\tfunc(a);\n", "b.txt"),
        ("\t \n\n\told  \n", "", "c.c"),
        ("\tfoo(a,b);\n", "  foo(a, b); \n", "d.c"),
        ("  \t\n", " \n", "e.txt"),
        (
            "\tif (n >= 3 && x++ != 7) arr[i] <<= 2;\n",
            "\tif (n > 3 && x != 7) arr[j] >>= 2;\n",
            "f.c",
        ),
        (
            "\tlet x = old::call(v);\n",
            "\tlet x = new::call(v);\n",
            "g.rs",
        ),
        (
            "\tclock-names = <&clk 1>;\n",
            "\tclock-rate = <&clk 2>;\n",
            "h.dts",
        ),
        (
            "print(\"0x%lx\", 0xffUL);\n",
            "print(\"1x%lx\", 0xeeUL);\n",
            "fmt.c",
        ),
        ("let n = 32u32;\n", "let n = 64u32;\n", "integer.rs"),
        ("\t\tfoo();\n", "\t\tbar();\n", "last.c"),
    ] {
        fs::write(root.join(file), old)?;
        git(root, &["add", file])?;
        fs::write(root.join(file), new)?;
    }
    for mode in ["plain", "porcelain", "color"] {
        same(root, &["diff", &format!("--word-diff={mode}")])?;
    }
    Ok(())
}

#[test]
fn mail_wraps_the_sender_and_scales_the_diffstat_to_72_columns() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    let path = root.join("moderately-long-filename.c");
    for name in ["A Developer With Many Names", "An Author With An Accent é"] {
        let text = (0..120)
            .map(|i| format!("value {i} {name}\n"))
            .collect::<String>();
        fs::write(&path, text)?;
        git(root, &["add", "-A"])?;
        let author = format!("{name} <an-extremely-long-mailbox-for-testing@example.invalid>");
        git(
            root,
            &["commit", "-q", "--author", &author, "-m", "wrapped sender"],
        )?;
        same(root, &["format-patch", "-1", "--stdout", "--no-signature"])?;
    }
    Ok(())
}
