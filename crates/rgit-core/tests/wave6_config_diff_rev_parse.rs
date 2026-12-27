use crate::common::Result;

#[test]
fn config_edit_model_and_foreign_lock() -> Result {
    use rgit_core::write::{ConfigEdit, ConfigMatch};
    use std::fs;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config");
    let lock = dir.path().join("config.lock");
    let initial = b"[m \"a\"]\n\tk = x\n";
    fs::write(&path, initial)?;
    fs::write(&lock, b"theirs")?;
    for edit in [
        ConfigEdit::ReplaceAll(b"m.a.k", b"y", ConfigMatch::All),
        ConfigEdit::RenameSection(b"m.a", b"n.b"),
    ] {
        assert!(edit.apply_file(&path).is_err());
        assert_eq!(fs::read(&path)?, initial);
        assert_eq!(fs::read(&lock)?, b"theirs");
    }
    fs::remove_file(lock)?;
    for bits in 0..16 {
        let mut bytes = String::from("[multi]\n");
        let mut expected = String::from("[multi]\n");
        let last = (0..4).rfind(|i| bits & (1 << i) != 0);
        for i in 0..4 {
            let hit = bits & (1 << i) != 0;
            bytes.push_str(&format!(
                "# {i}\n k = {}\n",
                if hit { "a.b" } else { "axb" }
            ));
            expected.push_str(&format!("# {i}\n"));
            if !hit {
                expected.push_str(" k = axb\n");
            }
            if last == Some(i) || last.is_none() && i == 3 {
                expected.push_str("\tk = new\n");
            }
        }
        fs::write(&path, bytes)?;
        assert!(
            ConfigEdit::ReplaceAll(b"multi.k", b"new", ConfigMatch::Fixed(b"a.b"))
                .apply_file(&path)?
        );
        assert_eq!(fs::read_to_string(&path)?, expected);
    }
    Ok(())
}
