use rgit_kernel::ssh_argv::{self, Variant};

#[test]
fn ssh_byte_classes_and_shell_word_round_trip() {
    for byte in u8::MIN..=u8::MAX {
        let atom_alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._";
        let path_allowed = !matches!(byte, 0..=31 | 127);
        assert_eq!(ssh_argv::name_byte(byte), atom_alphabet.contains(&byte));
        assert_eq!(ssh_argv::first_byte_allowed(byte), byte != b'-');
        assert_eq!(ssh_argv::path_byte(byte), path_allowed);
        assert_eq!(ssh_argv::quote_byte(byte), byte == b'\'');
        for candidate in [[byte, b'x'], [b'x', byte]] {
            assert_eq!(
                ssh_argv::name(&candidate),
                candidate[0] != b'-' && candidate.iter().all(|b| atom_alphabet.contains(b))
            );
            assert_eq!(
                ssh_argv::quote_path(&candidate).is_ok(),
                path_allowed && candidate[0] != b'-'
            );
        }
    }
    assert!(ssh_argv::quote_path(b"").is_err());
    assert!(!ssh_argv::name(b""));

    // Decode the generated word independently with the POSIX single-quote
    // state machine. Anything other than literal bytes or a quoted apostrophe
    // outside single quotes would be interpreted by the remote shell.
    for seed in 0_u64..512 {
        let mut state = seed + 1;
        let mut input = vec![b'/'];
        for _ in 0..64 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let byte = (state >> 32) as u8;
            input.push(if byte < 32 || byte == 127 {
                b'\''
            } else {
                byte
            });
        }
        let word = ssh_argv::quote_path(&input).unwrap_or_default();
        let mut quoted = false;
        let mut decoded = Vec::new();
        let mut bytes = word.into_iter();
        while let Some(byte) = bytes.next() {
            match (quoted, byte) {
                (_, b'\'') => quoted = !quoted,
                (true, byte) => decoded.push(byte),
                (false, b'\\') => {
                    assert_eq!(bytes.next(), Some(b'\''));
                    decoded.push(b'\'');
                }
                (false, byte) => panic!("unquoted byte {byte}"),
            }
        }
        assert!(!quoted);
        assert_eq!(decoded, input);
    }
}

#[test]
fn each_ssh_variant_has_one_spelling_and_case_is_ignored() {
    for (name, variant) in [
        ("auto", Variant::Auto),
        ("ssh", Variant::Ssh),
        ("simple", Variant::Simple),
        ("plink", Variant::Plink),
        ("tortoiseplink", Variant::TortoisePlink),
        ("putty", Variant::Putty),
        ("riser", Variant::Riser),
    ] {
        assert_eq!(Variant::parse(name.as_bytes()), Some(variant));
        assert_eq!(
            Variant::parse(name.to_ascii_uppercase().as_bytes()),
            Some(variant)
        );
        assert_eq!(Variant::parse(format!("{name} ").as_bytes()), None);
    }
    assert_eq!(Variant::detect(b"custom"), Variant::Simple);
}
