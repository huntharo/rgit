//! C Git oracles on both checked-out trees and standalone, index-free bare clones.
use crate::support::{Result, git, rgit, same};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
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
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", subject])?;
    Ok(())
}

fn clone_bare(root: &Path) -> Result<tempfile::TempDir> {
    let bare = tempfile::tempdir()?;
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            ".",
            bare.path().to_str().ok_or("path")?,
        ],
    )?;
    assert!(!bare.path().join("index").exists());
    Ok(bare)
}

#[test]
fn language_drivers_use_the_selected_source_in_bare_and_worktree_diffs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1")?;
    fs::write(
        root.join(".gitattributes"),
        "*.[ch] diff=cpp\n*.rs diff=rust\n*.dts[io] diff=dts\n",
    )?;
    for name in ["pci_walk_bus", "pci_walk_bus_locked"] {
        for (file, heading) in [
            ("one.c", "int handle(void)\n{\nretry:"),
            ("two.h", "int other(void)\n{\nout_drop:"),
            (
                "module.rs",
                "pub(crate) fn module() {\n    mod __module_init {{",
            ),
            ("clocks.dtsi", "/ {\n\tcamcc: clock-controller@ade0000 {"),
        ] {
            fs::write(
                root.join(file),
                format!("{heading}\n\t// a\n\t// b\n\t// c\n\t// d\n\t{name}(bus, arg);\n}}\n"),
            )?;
        }
        commit(root, name)?;
    }
    let bare = clone_bare(root)?;
    let args = ["diff", "--word-diff=plain", "HEAD^..HEAD"];
    let expected = git(root, &args)?.stdout;
    let patch = std::str::from_utf8(&expected)?;
    for snippet in [
        "[-pci_walk_bus-]{+pci_walk_bus_locked+}(bus,",
        "@@ int handle(void)",
        "@@ int other(void)",
        "@@ mod __module_init {{",
        "@@ camcc: clock-controller@ade0000 {",
    ] {
        assert!(patch.contains(snippet), "{patch}");
    }
    for dir in [root, bare.path()] {
        same(dir, &args)?;
        same(dir, &["diff", "HEAD^", "HEAD"])?;
        for source in [&["--attr-source=HEAD"][..], &["-c", "attr.tree=HEAD"]] {
            let selected = [source, &args].concat();
            same(dir, &selected)?;
            assert_eq!(rgit(dir, &selected)?.stdout, expected);
        }
    }
    Ok(())
}

#[test]
fn blame_width_depends_on_visible_markers_and_object_format() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash)?;
        for text in ["original", "changed"] {
            fs::write(root.join("file"), format!("root\n{text}\n"))?;
            commit(root, text)?;
        }
        let bare = clone_bare(root)?;
        for dir in [root, bare.path()] {
            for range in ["2,2", "1,2"] {
                for options in [
                    &["blame"][..],
                    &["-c", "core.abbrev=9", "blame"],
                    &["-c", "core.abbrev=9", "blame", "--abbrev=6"],
                    &["blame", "--abbrev=0"],
                    &["blame", "-l"],
                    &["blame", "-b"],
                    &["blame", "--root"],
                ] {
                    same(
                        dir,
                        &[options, &["-L", range, "HEAD", "--", "file"]].concat(),
                    )?;
                }
            }
        }
    }
    Ok(())
}
