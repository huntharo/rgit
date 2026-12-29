use rgit_kernel::reftable::{
    Block, BlockBuilder, BlockKind, Entry, Error, Hash, Header, LogUpdate, Record, RefValue,
    Sections, Version, geometric_suffix, log_key, merge, put_varint, read_varint,
};

#[test]
fn varints_match_format_boundaries() -> Result<(), Error> {
    for (value, expected) in [
        (0, &[0][..]),
        (127, &[127][..]),
        (128, &[0x80, 0][..]),
        (255, &[0x80, 0x7f][..]),
        (256, &[0x81, 0][..]),
        (0x4080, &[0x80, 0x80, 0][..]),
        (
            u64::MAX,
            &[0x80, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0x7f][..],
        ),
    ] {
        let mut bytes = Vec::new();
        put_varint(value, &mut bytes);
        assert_eq!(bytes, expected);
        bytes.push(0xff);
        assert_eq!(read_varint(&bytes)?, (value, expected.len()));
    }
    assert_eq!(read_varint(&[0x80]), Err(Error::Truncated));
    assert_eq!(read_varint(&[0xff; 10]), Err(Error::Overflow));
    Ok(())
}

#[test]
fn headers_and_footer_crc_are_byte_exact() -> Result<(), Error> {
    // Version 2 empty-table envelope. The CRC was generated independently
    // over the repeated header and five zero offsets with Python's zlib.
    for (header, crc) in [
        (
            Header::unaligned(Hash::Sha1, 1, 7),
            [0xdc, 0x0b, 0x72, 0x39],
        ),
        (
            Header::unaligned(Hash::Sha256, 1, 7),
            [0x87, 0xaf, 0x65, 0xe8],
        ),
    ] {
        let sections = Sections::default();
        let mut bytes = header.encode()?;
        let foot = sections.encode(header)?;
        assert_eq!(foot.len(), header.version.footer_size());
        assert_eq!(foot[foot.len() - 4..], crc);
        bytes.extend_from_slice(&foot);
        assert_eq!(
            Sections::decode(&bytes)?,
            (header, sections, header.version.header_size())
        );
        let size = bytes.len();
        bytes[size - 5] ^= 1;
        assert_eq!(Sections::decode(&bytes), Err(Error::Checksum));
    }
    let mut v2_sha1 = Header::unaligned(Hash::Sha1, 1, 1);
    v2_sha1.version = Version::V2;
    assert_eq!(&v2_sha1.encode()?[24..], b"sha1");
    assert_eq!(Header::decode(&v2_sha1.encode()?)?, v2_sha1);
    Ok(())
}

fn reference(key: impl Into<Vec<u8>>, update: u64, value: RefValue) -> Entry {
    Entry {
        key: key.into(),
        record: Record::Ref { update, value },
    }
}

#[test]
fn compressed_keys_round_trip_and_search_across_restarts() -> Result<(), Error> {
    for hash in [Hash::Sha1, Hash::Sha256] {
        let header = Header::unaligned(hash, 70, 90);
        let oid = vec![1; hash.width()];
        let peeled = vec![2; hash.width()];
        let entries: Vec<_> = (0..66)
            .map(|i| {
                reference(
                    format!("refs/heads/branch-{i:03}").into_bytes(),
                    70 + i % 21,
                    match i % 4 {
                        0 => RefValue::Deletion,
                        1 => RefValue::Direct(oid.clone()),
                        2 => RefValue::Peeled(oid.clone(), peeled.clone()),
                        _ => RefValue::Symbolic(b"refs/heads/target".to_vec()),
                    },
                )
            })
            .collect();
        let mut writer = BlockBuilder::new(BlockKind::Ref, header, true, 4096);
        for entry in &entries {
            assert!(writer.push(entry)?);
        }
        let bytes = writer.finish()?;
        let block = Block::decode(&bytes, header, true)?;
        for entry in &entries {
            assert_eq!(block.find(&entry.key), Some(entry));
        }
        assert_eq!(
            block.lower_bound(b"refs/heads/branch-015a"),
            Some(&entries[16])
        );
        assert_eq!(block.lower_bound(b""), Some(&entries[0]));
        assert_eq!(block.lower_bound(b"z"), None);
        assert_eq!(block.find(b"refs/heads/branch-066"), None);
        assert_eq!(block.into_entries(), entries);

        let mut malformed = bytes.clone();
        malformed[header.version.header_size() + 4] = 1;
        assert!(matches!(
            Block::decode(&malformed, header, true),
            Err(Error::Restart)
        ));
        let mut malformed = bytes.clone();
        let last = malformed.len() - 1;
        malformed[last] = 0;
        assert!(matches!(
            Block::decode(&malformed, header, true),
            Err(Error::Restart)
        ));
        assert!(Block::decode(&bytes[..bytes.len() - 1], header, true).is_err());
    }
    Ok(())
}

#[test]
fn object_log_and_index_records_round_trip() -> Result<(), Error> {
    let header = Header::unaligned(Hash::Sha256, 1, 2);
    let fixtures = [
        (
            BlockKind::Object,
            vec![
                Entry {
                    key: b"10".to_vec(),
                    record: Record::Object(vec![]),
                },
                Entry {
                    key: b"11".to_vec(),
                    record: Record::Object(vec![0, 17_000]),
                },
                Entry {
                    key: b"12".to_vec(),
                    record: Record::Object((0..8).map(|i| i * 4096).collect()),
                },
            ],
        ),
        (
            BlockKind::Log,
            vec![
                Entry {
                    key: log_key(b"refs/heads/test", 2)?,
                    record: Record::Log(Some(LogUpdate {
                        old: vec![0; 32],
                        new: vec![1; 32],
                        name: b"Writer".to_vec(),
                        email: b"writer@example.test".to_vec(),
                        seconds: 1_760_000_000,
                        offset_hhmm: -800,
                        message: b"ref update".to_vec(),
                    })),
                },
                Entry {
                    key: log_key(b"refs/heads/test", 1)?,
                    record: Record::Log(None),
                },
            ],
        ),
        (
            BlockKind::Index,
            vec![
                Entry {
                    key: b"refs/tags/a".to_vec(),
                    record: Record::Index(0),
                },
                Entry {
                    key: b"refs/tags/z".to_vec(),
                    record: Record::Index(42_000),
                },
            ],
        ),
    ];
    for (kind, entries) in fixtures {
        let mut writer = BlockBuilder::new(kind, header, false, 4096);
        for entry in &entries {
            assert!(writer.push(entry)?);
        }
        let bytes = writer.finish()?;
        let block = Block::decode(&bytes, header, false)?;
        for entry in &entries {
            assert_eq!(block.find(&entry.key), Some(entry));
        }
        assert_eq!(block.into_entries(), entries);
    }
    Ok(())
}

#[test]
fn merge_preserves_winners_and_tombstones() -> Result<(), Error> {
    use rgit_kernel::reftable::Table;
    let direct = RefValue::Direct(vec![1; 20]);
    let old = Table {
        header: Header::unaligned(Hash::Sha1, 1, 2),
        refs: vec![
            reference(b"a", 1, direct.clone()),
            reference(b"z", 2, direct.clone()),
        ],
        logs: vec![],
    };
    let new = Table {
        header: Header::unaligned(Hash::Sha1, 4, 4),
        refs: vec![
            reference(b"a", 4, RefValue::Deletion),
            reference(b"b", 4, direct),
        ],
        logs: vec![],
    };
    let compacted = merge(&[&old, &new])?.ok_or(Error::Value)?;
    assert_eq!(compacted.header, Header::unaligned(Hash::Sha1, 1, 4));
    assert_eq!(
        compacted.refs,
        [
            new.refs[0].clone(),
            new.refs[1].clone(),
            old.refs[1].clone()
        ]
    );
    assert_eq!(merge(&[&new, &old]), Err(Error::UpdateRange));
    assert_eq!(merge(&[&old, &old]), Err(Error::UpdateRange));
    assert_eq!(geometric_suffix(&[800, 200, 100, 70]), Some(1));
    assert_eq!(geometric_suffix(&[800, 200, 100, 40]), None);
    Ok(())
}

#[test]
fn footer_objects_zero_allows_valid_object_id_len_and_rejects_invalid() -> Result<(), Error> {
    for (hash, max_id_len) in [(Hash::Sha1, 20u8), (Hash::Sha256, 31u8)] {
        let header = Header::unaligned(hash, 1, 2);
        // C Git writes a non-zero `object_id_len` (commonly 2) even when
        // `objects == 0` on multi-block tombstone-only or symbolic-only tables.
        for valid in [0u8, 2, 4, max_id_len] {
            let sections = Sections {
                object_id_len: valid,
                ..Sections::default()
            };
            let mut bytes = header.encode()?;
            bytes.extend_from_slice(&sections.encode(header)?);
            let (decoded_header, decoded_sections, end) = Sections::decode(&bytes)?;
            assert_eq!(decoded_header, header);
            assert_eq!(decoded_sections, sections);
            assert_eq!(end, header.version.header_size());
        }
        // Still reject invalid `object_id_len` (1 or exceeding hash width / 5-bit range)
        // and non-zero `object_index` when `objects == 0`.
        for invalid in [1u8, max_id_len + 1, 32] {
            let sections = Sections {
                object_id_len: invalid,
                ..Sections::default()
            };
            assert_eq!(sections.encode(header), Err(Error::Position));
        }
        let bad_index = Sections {
            object_id_len: 2,
            object_index: header.version.header_size() as u64,
            ..Sections::default()
        };
        let mut bytes = header.encode()?;
        bytes.extend_from_slice(&bad_index.encode(header).unwrap_or_default());
        assert_eq!(bad_index.encode(header), Err(Error::Position));
        // Non-zero `objects` still strictly requires `object_id_len` in `2..=max_id_len`.
        for invalid in [0u8, 1, max_id_len + 1, 32] {
            let sections = Sections {
                objects: header.version.header_size() as u64,
                object_id_len: invalid,
                ..Sections::default()
            };
            assert_eq!(sections.encode(header), Err(Error::Position));
        }
    }
    Ok(())
}
