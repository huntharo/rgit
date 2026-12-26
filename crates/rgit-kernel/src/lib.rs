//! Byte-oriented Git format and repository algorithms with no I/O.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

extern crate alloc;

use alloc::vec::Vec;

pub mod bundle;
pub mod commit_graph;
pub mod config;
pub mod dag;
pub mod index;
pub mod merge;
pub mod object;
pub mod oid;
pub mod pack;
pub mod pack_keep;
pub mod path;
pub mod pktline;
pub mod refname;
pub mod reftable;
pub mod resolve_undo;
pub mod ssh_argv;
pub mod sshsig;
pub mod transport;
pub mod tree;
pub mod write_plan;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KernelError {
    Allocation,
    Overflow,
    Truncated,
    InvalidOid,
    InvalidHex,
    InvalidObjectHeader,
    ObjectLengthMismatch,
    InvalidPath,
    InvalidRefName,
    InvalidTreeMode,
    InvalidTreeOrder,
    InvalidIndexHeader,
    InvalidPackVarint,
    InvalidPackOffset,
    InvalidPackDelta,
    InvalidIndexEntry,
    InvalidIndexOrder,
    InvalidIndexChecksum,
    UnsupportedIndexExtension,
    InvalidGraph,
    Cycle,
    UnsupportedWrite,
    InvalidWritePlan,
}

/// Allocate room before writing, so size and allocation failures are typed.
fn buffer<T>(capacity: usize) -> Result<Vec<T>, KernelError> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(capacity)
        .map_err(|_| KernelError::Allocation)?;
    Ok(output)
}

fn filled<T: Copy>(length: usize, value: T) -> Result<Vec<T>, KernelError> {
    let mut output = buffer(length)?;
    output.resize(length, value);
    Ok(output)
}

#[cfg(test)]
mod scaling {
    pub(super) extern crate std;
    use super::{
        KernelError, index,
        oid::{HashKind, Oid},
        tree,
    };
    use alloc::{format, vec::Vec};
    use core::cell::Cell;

    std::thread_local! {
        pub(super) static REF_PROBES: Cell<usize> = const {Cell::new(0)};
        pub(super) static PAIRS: Cell<usize> = const {Cell::new(0)};
        pub(super) static COMPARISONS: Cell<usize> = const {Cell::new(0)};
    }

    #[test]
    fn scaling_codec_order_checks() -> Result<(), KernelError> {
        let work = |n: usize| -> Result<[usize; 2], KernelError> {
            let hash = HashKind::Sha1;
            let oid = Oid::from_bytes(hash, &[1; 20])?;
            let names: Vec<_> = (0..n).map(|i| format!("entry-{i:06}")).collect();
            let mut stat = [0; 10];
            stat[6] = 0o100644;
            let rows: Vec<_> = names
                .iter()
                .map(|name| index::Entry {
                    stat,
                    oid,
                    stage: 0,
                    assume_valid: false,
                    skip_worktree: false,
                    intent_to_add: false,
                    path: name.as_bytes(),
                })
                .collect();
            let dirs: Vec<_> = names
                .iter()
                .map(|name| tree::TreeEntry {
                    mode: tree::TreeMode::Tree,
                    name: name.as_bytes(),
                    oid,
                })
                .collect();
            PAIRS.set(0);
            COMPARISONS.set(0);
            let mut bytes = index::encode_body(&rows, index::Version::V2, hash)?;
            bytes.extend_from_slice(&[0; 20]);
            assert_eq!(index::decode(&bytes, hash)?.entries, rows);
            let bytes = tree::encode(&dirs, hash)?;
            assert_eq!(tree::decode(&bytes, hash)?, dirs);
            Ok([PAIRS.get(), COMPARISONS.get()])
        };
        let small = work(100)?;
        let large = work(1000)?;
        std::eprintln!("index pairs/tree comparisons {small:?} -> {large:?}");
        for i in 0..2 {
            assert!(
                small[i] > 0 && large[i] > 0 && large[i] <= small[i] * 18,
                "{small:?} -> {large:?}"
            );
        }
        Ok(())
    }
}
