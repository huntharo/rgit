use rgit_kernel::reftable::{
    Block, BlockBuilder, BlockKind, Entry, Error, Hash, Header, LogUpdate, Record, Table, log_key,
    merge,
};

#[test]
fn historical_log_edits_keep_the_original_key_through_partial_compaction() -> Result<(), Error> {
    let name = b"refs/heads/deleted";
    let historical = log_key(name, 2)?;
    for hash in [Hash::Sha1, Hash::Sha256] {
        let update = LogUpdate {
            old: vec![1; hash.width()],
            new: vec![2; hash.width()],
            name: b"Test".to_vec(),
            email: b"test@example.invalid".to_vec(),
            seconds: 1,
            offset_hhmm: 0,
            message: b"update\n".to_vec(),
        };
        let old = Table {
            header: Header::unaligned(hash, 1, 2),
            refs: vec![],
            logs: vec![Entry {
                key: historical.clone(),
                record: Record::Log(Some(update.clone())),
            }],
        };
        for value in [None, Some(update.clone())] {
            let header = Header::unaligned(hash, 4, 5);
            let edit = Entry {
                key: historical.clone(),
                record: Record::Log(value),
            };
            let mut writer = BlockBuilder::new(BlockKind::Log, header, false, 4096);
            writer.push(&edit)?;
            let encoded = writer.finish()?;
            assert_eq!(
                Block::decode(&encoded, header, false)?.into_entries(),
                vec![edit.clone()]
            );
            let last = Table {
                header,
                refs: vec![],
                logs: vec![edit.clone()],
            };
            let middle = Table {
                header: Header::unaligned(hash, 3, 3),
                refs: vec![],
                logs: vec![],
            };
            let suffix = merge(&[&middle, &last])?.ok_or(Error::Truncated)?;
            assert_eq!(suffix.header.min, 3);
            let result = merge(&[&old, &suffix])?.ok_or(Error::Truncated)?;
            assert_eq!(result.logs, vec![edit]);

            let future = Entry {
                key: log_key(name, 6)?,
                record: Record::Log(None),
            };
            let mut writer = BlockBuilder::new(BlockKind::Log, header, false, 4096);
            assert!(matches!(writer.push(&future), Err(Error::UpdateRange)));
        }
    }
    Ok(())
}
