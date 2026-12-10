use rgit_kernel::{
    pktline::{self, Error, Header},
    transport::{Refusal, Rewrite, Scheme, rewrite, scheme},
};

#[test]
fn pktline_control_frames_and_maximum_payload() {
    assert_eq!(pktline::header(*b"0000"), Ok(Header::Flush));
    assert_eq!(pktline::header(*b"0001"), Ok(Header::Delimiter));
    assert_eq!(pktline::header(*b"0002"), Ok(Header::ResponseEnd));
    assert_eq!(pktline::header(*b"0003"), Err(Error::InvalidLength));
    assert_eq!(pktline::header(*b"0004"), Ok(Header::Data(0)));
    assert_eq!(pktline::header(*b"g000"), Err(Error::InvalidHex));
    assert_eq!(pktline::header(*b"FFF0"), Ok(Header::Data(65_516)));
    assert_eq!(pktline::header(*b"fff1"), Err(Error::InvalidLength));

    let mut bytes = Vec::new();
    let largest = vec![b'x'; pktline::MAX_PACKET - 4];
    assert_eq!(pktline::append(&mut bytes, &largest), Ok(()));
    assert_eq!(&bytes[..4], b"fff0");
    assert_eq!(&bytes[4..], &largest);
    let too_big = vec![0; largest.len() + 1];
    assert_eq!(
        pktline::append(&mut bytes, &too_big),
        Err(Error::InvalidLength)
    );
    assert_eq!(bytes.len(), pktline::MAX_PACKET);
}

#[test]
fn rewrite_longest_prefix_is_checked_for_helper_syntax() {
    let rules = [
        Rewrite {
            prefix: b"alias:",
            replacement: b"https://example.test/",
        },
        Rewrite {
            prefix: b"alias:private/",
            replacement: b"ext::blocked/",
        },
        Rewrite {
            prefix: b"alias:",
            replacement: b"ssh://git@other.test/",
        },
    ];
    let raw = b"alias:repo.git";
    let Ok(Some(rewritten)) = rewrite(raw, &rules) else {
        panic!("expected the first tied rewrite");
    };
    assert_eq!(&rewritten, b"https://example.test/repo.git");
    assert_eq!(scheme(&rewritten), Ok(Scheme::Https));
    let Ok(Some(denied)) = rewrite(b"alias:private/repo.git", &rules) else {
        panic!("expected the longest rewrite");
    };
    assert_eq!(scheme(&denied), Err(Refusal::RemoteHelper));
    assert_eq!(
        scheme(b"https://example.test/white space"),
        Err(Refusal::InvalidUrl)
    );
}

#[test]
fn protocol_v2_predicates_cover_all_bytes() {
    use rgit_kernel::transport::{capability_key_byte, server_option_byte, shallow_revision_byte};

    let key_alphabet = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";
    for byte in u8::MIN..=u8::MAX {
        assert_eq!(capability_key_byte(byte), key_alphabet.contains(&byte));
        assert_eq!(server_option_byte(byte), byte != b'\n' && byte != b'\0');
        assert_eq!(
            shallow_revision_byte(byte),
            !byte.is_ascii_control() && byte != b' '
        );
    }
}
