use rgit_kernel::dag::Dag;
use rgit_kernel::index::{self, Entry as IndexEntry, Version as IndexVersion};
use rgit_kernel::merge::{BlobPlan, merge_blob};
use rgit_kernel::oid::{HashKind, Oid};
use rgit_kernel::pktline::{self, Header as PacketHeader};
use rgit_kernel::reftable::{
    Block, BlockBuilder, BlockKind, Entry as RefEntry, Hash, Header, Record, RefValue,
};
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

macro_rules! ok {
    ($value:expr, $message:literal) => {
        match $value {
            Ok(value) => value,
            Err(error) => panic!("{}: {error:?}", $message),
        }
    };
}

fn oid(byte: u8) -> Oid {
    ok!(
        Oid::from_bytes(HashKind::Sha1, &[byte; 20]),
        "fixed-width oid"
    )
}

fn assert_tenfold_budget(label: &str, small: usize, large: usize, max_ratio: usize) {
    assert!(small > 0, "{label}: small work must be nonzero");
    assert!(
        large <= small.saturating_mul(max_ratio),
        "{label}: 10x input grew from {small} to {large} work units (budget {max_ratio}x)"
    );
}

fn index_work(count: usize) -> usize {
    let paths = (0..count)
        .map(|index| format!("file-{index:06}"))
        .collect::<Vec<_>>();
    let entries = paths
        .iter()
        .map(|path| {
            let mut stat = [0; 10];
            stat[6] = 0o100644;
            IndexEntry {
                stat,
                oid: oid(1),
                stage: 0,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
                path: path.as_bytes(),
            }
        })
        .collect::<Vec<_>>();
    let mut bytes = ok!(
        index::encode_body(&entries, IndexVersion::V2, HashKind::Sha1),
        "encode index"
    );
    bytes.extend_from_slice(&[0; 20]);
    let decoded = ok!(index::decode(&bytes, HashKind::Sha1), "decode index");
    assert_eq!(decoded.entries.len(), count);
    bytes.len() + decoded.entries.len()
}

fn tree_work(count: usize) -> usize {
    let names = (0..count)
        .map(|index| format!("file-{index:06}"))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| TreeEntry {
            mode: TreeMode::File,
            name: name.as_bytes(),
            oid: oid(2),
        })
        .collect::<Vec<_>>();
    let bytes = ok!(tree::encode(&entries, HashKind::Sha1), "encode tree");
    let decoded = ok!(tree::decode(&bytes, HashKind::Sha1), "decode tree");
    assert_eq!(decoded.len(), count);
    bytes.len() + decoded.len()
}

fn dag_work(nodes: usize) -> usize {
    let mut offsets = Vec::with_capacity(nodes + 1);
    let mut parents = Vec::with_capacity(nodes.saturating_sub(1));
    offsets.push(0);
    for node in 0..nodes {
        if node > 0 {
            parents.push(node - 1);
        }
        offsets.push(parents.len());
    }
    let dag = ok!(Dag::new(&offsets, &parents), "chain dag");
    assert_eq!(
        ok!(dag.merge_base_all(nodes - 1, nodes / 2), "merge base"),
        vec![nodes / 2]
    );
    offsets.len() + parents.len()
}

fn reftable_work(count: usize) -> usize {
    let header = Header::unaligned(Hash::Sha1, 1, 1);
    let mut builder = BlockBuilder::new(BlockKind::Ref, header, false, 65_535);
    let entries = (0..count)
        .map(|index| RefEntry {
            key: format!("refs/heads/branch-{index:06}").into_bytes(),
            record: Record::Ref {
                update: 1,
                value: RefValue::Direct(vec![index as u8; 20]),
            },
        })
        .collect::<Vec<_>>();
    for entry in &entries {
        assert!(ok!(builder.push(entry), "valid ref record"));
    }
    let bytes = ok!(builder.finish(), "finish ref block");
    let block = ok!(Block::decode(&bytes, header, false), "decode ref block");
    for probe in [0, count / 2, count - 1] {
        assert_eq!(
            block
                .find(format!("refs/heads/branch-{probe:06}").as_bytes())
                .map(|entry| entry.key.as_slice()),
            Some(entries[probe].key.as_slice())
        );
    }
    bytes.len() + entries.iter().map(|entry| entry.key.len()).sum::<usize>()
}

fn pktline_work(count: usize) -> usize {
    let mut bytes = Vec::new();
    for _ in 0..count {
        ok!(pktline::append(&mut bytes, b"payload\n"), "encode packet");
    }
    let mut offset = 0;
    let mut packets = 0;
    while offset < bytes.len() {
        let raw: [u8; 4] = ok!(bytes[offset..offset + 4].try_into(), "packet header");
        let PacketHeader::Data(length) = ok!(pktline::header(raw), "decode packet") else {
            panic!("data packet expected");
        };
        offset += 4 + length;
        packets += 1;
    }
    assert_eq!(packets, count);
    bytes.len() + packets
}

fn line_merge_work(lines: usize) -> usize {
    let make = |prefix: &str| {
        (0..lines)
            .map(|index| format!("{prefix}-{index:06}\n"))
            .collect::<String>()
            .into_bytes()
    };
    let base = make("base");
    let ours = make("ours");
    let theirs = make("theirs");
    let BlobPlan::Conflict(output) = ok!(
        merge_blob(&base, &ours, &theirs, b"ours", b"theirs"),
        "bounded merge"
    ) else {
        panic!("disjoint replacements must conflict");
    };
    base.len() + ours.len() + theirs.len() + output.len()
}

#[test]
fn serialized_formats_hold_linear_byte_and_record_budgets() {
    for (label, work) in [
        ("index", index_work as fn(usize) -> usize),
        ("tree", tree_work),
        ("pkt-line", pktline_work),
    ] {
        let ten = work(10);
        let hundred = work(100);
        let thousand = work(1_000);
        assert_tenfold_budget(label, ten, hundred, 12);
        assert_tenfold_budget(label, hundred, thousand, 12);
    }
}

#[test]
fn graph_reftable_and_line_merge_hold_subquadratic_budgets() {
    for (label, work) in [
        ("merge-base", dag_work as fn(usize) -> usize),
        ("reftable", reftable_work),
        ("line-merge", line_merge_work),
    ] {
        let ten = work(10);
        let hundred = work(100);
        let thousand = work(1_000);
        assert_tenfold_budget(label, ten, hundred, 14);
        assert_tenfold_budget(label, hundred, thousand, 14);
    }
}
