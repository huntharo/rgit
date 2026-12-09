//! Seeded reftable state-machine checks against an independent map oracle.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use rgit_kernel::reftable::{Entry, Hash, Header, Record, RefValue, Table, merge, validate_stack};

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn choose(&mut self, length: usize) -> usize {
        (self.next() as usize) % length
    }
}

fn scenario(seed: u64, hash: Hash) {
    let names: [&[u8]; 7] = [
        b"HEAD",
        b"refs/heads/main",
        b"refs/heads/topic",
        b"refs/heads/zeta",
        b"refs/remotes/origin/main",
        b"refs/tags/v1",
        b"refs/tags/v2",
    ];
    let mut random = SplitMix64(seed);
    let mut oracle = BTreeMap::<Vec<u8>, RefValue>::new();
    let mut tables = Vec::new();

    for update in 1..=24u64 {
        let mut batch = BTreeMap::new();
        let width = 1 + random.choose(3);
        while batch.len() < width {
            let name = names[random.choose(names.len())].to_vec();
            let value = match random.choose(4) {
                0 => RefValue::Deletion,
                1 => RefValue::Symbolic(b"refs/heads/main".to_vec()),
                _ => RefValue::Direct(vec![random.next() as u8; hash.width()]),
            };
            batch.insert(name, value);
        }
        oracle.extend(batch.clone());
        tables.push(Table {
            header: Header::unaligned(hash, update, update),
            refs: batch
                .into_iter()
                .map(|(key, value)| Entry {
                    key,
                    record: Record::Ref { update, value },
                })
                .collect(),
            logs: Vec::new(),
        });
        assert!(
            validate_stack(tables.iter().map(|table| table.header)).is_ok(),
            "ordered update ranges, seed={seed:#x}, update={update}"
        );
        let references = tables.iter().collect::<Vec<_>>();
        let Ok(Some(compacted)) = merge(&references) else {
            panic!("nonempty valid reftable stack, seed={seed:#x}, update={update}");
        };

        let actual = compacted
            .refs
            .iter()
            .map(|entry| {
                let Record::Ref { value, .. } = &entry.record else {
                    panic!("reference record expected");
                };
                (entry.key.clone(), value.clone())
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, oracle, "seed={seed:#x}, update={update}");

        let expected_heads = oracle
            .keys()
            .filter(|name| name.starts_with(b"refs/heads/"))
            .cloned()
            .collect::<Vec<_>>();
        let actual_heads = compacted
            .refs
            .iter()
            .map(|entry| &entry.key)
            .skip_while(|name| name.as_slice() < b"refs/heads/")
            .take_while(|name| name.starts_with(b"refs/heads/"))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(actual_heads, expected_heads, "prefix query, seed={seed:#x}");

        if update.is_multiple_of(6) {
            tables = vec![compacted];
        }
    }
}

#[test]
fn seeded_reftable_batches_match_map_oracle_through_compaction() {
    let mut seeds = SplitMix64(0x356b_0000_0000_0001);
    for index in 0usize..64 {
        let hash = if index.is_multiple_of(2) {
            Hash::Sha1
        } else {
            Hash::Sha256
        };
        scenario(seeds.next(), hash);
    }
}
