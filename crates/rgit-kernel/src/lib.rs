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
