//! Expected values come from evaluating the Lean definitions in formal/spec/Bridge.lean.
//! check_spec.py regenerates them. Cargo needs neither a Lean installation nor a network.
use rgit_kernel::{KernelError, dag::Dag, index, pack, path, reftable as rt};
use std::collections::BTreeMap;

const VECTORS: &str = include_str!("../../../formal/spec/model-vectors.txt");

fn answers(domain: &str) -> Vec<&'static str> {
    VECTORS
        .lines()
        .filter_map(|line| line.strip_prefix(domain))
        .collect()
}

#[test]
fn component_acceptance() {
    let samples = [
        "",
        ".",
        "..",
        "foo.",
        "foo ",
        "foo",
        ".GiT",
        "GIT~1",
        "git~10",
        ".g\u{200c}it",
        "git~\u{feff}1",
        "\u{200c}",
        "..\u{200c}",
        "longname:",
    ];
    let mut bits = String::new();
    let mut check = |name: &[u8]| {
        bits.push(if path::validate_component(name).is_ok() {
            '1'
        } else {
            '0'
        });
    };
    for s in samples {
        check(s.as_bytes());
    }
    for b in 0..=255 {
        check(&[b'a', b, b'b']);
        check(&[b'a', b]);
    }
    assert_eq!(answers("path "), [bits]);
}

#[test]
fn all_four_node_best_bases() -> Result<(), KernelError> {
    let mut actual = Vec::new();
    for mask in 0..64 {
        let mut offsets = vec![0];
        let mut parents = vec![];
        for child in 0..4 {
            for parent in child + 1..4 {
                let bit = parent * (parent - 1) / 2 + child;
                if mask & (1 << bit) != 0 {
                    parents.push(parent);
                }
            }
            offsets.push(parents.len());
        }
        let graph = Dag::new(&offsets, &parents)?;
        let mut row = mask.to_string();
        for left in 0..4 {
            for right in 0..4 {
                let mut bases = 0;
                for i in graph.merge_base_all(left, right)? {
                    assert!(i < 4 && bases & (1 << i) == 0);
                    bases |= 1 << i;
                }
                row.push(' ');
                row.push_str(&bases.to_string());
            }
        }
        actual.push(row);
    }
    assert_eq!(answers("dag "), actual);
    Ok(())
}

#[test]
fn canonical_stage_insertion() -> Result<(), KernelError> {
    let mut actual = vec![];
    for mask in [0, 1, 2, 4, 6, 8, 10, 12, 14] {
        let mut initial =
            BTreeMap::from([((vec![b'a'], 0), 0o100644), ((vec![b'c'], 0), 0o100644)]);
        for i in 0..4 {
            if mask & (1 << i) != 0 {
                initial.insert((vec![b'b'], i), 0o100644);
            }
        }
        for stage in 0..4 {
            let mut rows = initial.clone();
            index::insert_stage(&mut rows, b"b", stage, 0o100755)?;
            let mut row = format!("{mask} {stage} ");
            for ((path, i), mode) in rows {
                assert_eq!(path.len(), 1);
                row.push_str(&format!("{}{i}{}", path[0], u8::from(mode == 0o100755)));
            }
            actual.push(row);
        }
        let before = initial.clone();
        assert_eq!(
            index::insert_stage(&mut initial, b"b", 4, 0o100755),
            Err(KernelError::InvalidIndexEntry)
        );
        assert_eq!(initial, before);
    }
    assert_eq!(answers("index "), actual);
    Ok(())
}

#[test]
fn block_prefixes_and_seek() -> Result<(), rt::Error> {
    for hash in [rt::Hash::Sha1, rt::Hash::Sha256] {
        let header = rt::Header::unaligned(hash, 1, 1);
        let mut builder = rt::BlockBuilder::new(rt::BlockKind::Ref, header, false, 65535);
        let mut entries = vec![];
        for n in 0..33 {
            let mut key = b"refs/heads/".to_vec();
            key.push(65 + n);
            let entry = rt::Entry {
                key,
                record: rt::Record::Ref {
                    update: 1,
                    value: rt::RefValue::Deletion,
                },
            };
            assert!(builder.push(&entry)?);
            entries.push(entry);
        }
        let bytes = builder.finish()?;
        // Check wire prefixes before decoding, so matching codec errors cannot cancel.
        let mut pos = 4;
        let mut lengths = vec![];
        for _ in &entries {
            let (prefix, n) = rt::read_varint(&bytes[pos..])?;
            lengths.push(prefix.to_string());
            pos += n;
            let (suffix, n) = rt::read_varint(&bytes[pos..])?;
            assert_eq!(suffix & 7, 0);
            pos += n + usize::try_from(suffix >> 3).map_err(|_| rt::Error::Overflow)?;
            let (delta, n) = rt::read_varint(&bytes[pos..])?;
            assert_eq!(delta, 0);
            pos += n;
        }
        assert_eq!(answers("block "), [lengths.join(" ")]);
        let block = rt::Block::decode(&bytes, header, false)?;
        for entry in &entries {
            assert_eq!(block.find(&entry.key), Some(entry));
        }
        assert_eq!(block.into_entries(), entries);
    }
    Ok(())
}

#[test]
fn compaction_with_tombstones() -> Result<(), rt::Error> {
    for hash in [rt::Hash::Sha1, rt::Hash::Sha256] {
        let mut bits = String::new();
        for mut code in 0..27 {
            let mut tables = vec![];
            for update in 1_u8..=3 {
                let mut refs = vec![];
                let kind = code % 3;
                code /= 3;
                let value = if kind == 1 {
                    rt::RefValue::Direct(vec![update; hash.width()])
                } else {
                    rt::RefValue::Deletion
                };
                let update = u64::from(update);
                if kind != 0 {
                    refs.push(rt::Entry {
                        key: b"a".to_vec(),
                        record: rt::Record::Ref { update, value },
                    });
                }
                tables.push(rt::Table {
                    header: rt::Header::unaligned(hash, update, update),
                    refs,
                    logs: vec![],
                });
            }
            let result =
                rt::merge(&tables.iter().collect::<Vec<_>>())?.ok_or(rt::Error::UpdateRange)?;
            match result.refs.as_slice() {
                [] => bits.push('0'),
                [
                    rt::Entry {
                        key,
                        record: rt::Record::Ref { update, value },
                    },
                ] => {
                    assert_eq!(key, b"a");
                    let deleted = *value == rt::RefValue::Deletion;
                    if !deleted {
                        let byte = u8::try_from(*update).map_err(|_| rt::Error::Overflow)?;
                        assert_eq!(*value, rt::RefValue::Direct(vec![byte; hash.width()]));
                    }
                    bits.push_str(&(2 * update + u64::from(deleted)).to_string());
                }
                _ => return Err(rt::Error::Order),
            }
        }
        assert_eq!(answers("compact "), [bits]);
    }
    Ok(())
}

#[test]
fn delta_base_matches_widened_arithmetic() {
    let inputs = (0..=64).chain((u64::MAX - 16)..=u64::MAX);
    for offset in inputs.clone() {
        for distance in inputs.clone() {
            let expected = if distance > 0 && 12 + u128::from(distance) <= u128::from(offset) {
                Ok(offset - distance)
            } else {
                Err(KernelError::InvalidPackOffset)
            };
            assert_eq!(
                pack::delta_base(offset, distance),
                expected,
                "{offset}, {distance}"
            );
        }
    }
}
