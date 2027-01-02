//! Isolated, anchored readers for Git's local files backend.
//!
//! Layout, config and object formats follow the public gitrepository-layout,
//! git-config and gitformat-pack manuals. No runtime executable or ambient
//! configuration participates in repository reads.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

pub(crate) mod alternates;
pub mod attributes;
pub(crate) mod bitmap;
pub(crate) mod commit_graph;
pub mod config;
pub mod config_query;
pub mod config_stack;

pub mod discover;
pub mod ignore;
pub mod odb;
pub mod refs;

pub(crate) mod glob;
pub(crate) mod index;
pub(crate) mod loose;
pub(crate) mod midx;
pub(crate) mod pack;

use std::{fmt, io::Read, path::PathBuf};

use crate::fsx::Anchor;
pub use discover::Repository;
pub use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

pub(crate) const METADATA_LIMIT: usize = 8 * 1024 * 1024;

/// Deterministic work counters for hot-path performance regression tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HotpathCounters {
    pub odb_opens: usize,
    pub pack_verifies: usize,
    pub pack_verify_bytes: u64,
    pub tree_builds: usize,
    pub tree_hashes: usize,
    pub add_candidates: usize,
    pub add_encoded_rows: usize,
    pub commit_blob_candidates: usize,
    pub add_merged_rows: usize,
    pub tree_writes: usize,
    pub object_reads: usize,
    pub packed_objects: usize,
    pub bloom_diffs: usize,
    pub active_bloom_probes: usize,
    pub grep_paths: usize,
    pub compact_stat_rows: usize,
    pub word_regex_transitions: usize,
    pub header_lookups: usize,
    pub pack_headers: usize,
    pub delta_header_bytes: usize,
    pub loose_header_probes: usize,
    pub pack_record_reads: usize,
    pub pack_catalog_opens: usize,
    pub odb_commit_reads: usize,
    pub odb_tree_reads: usize,
    pub odb_blob_reads: usize,
    pub streamed_blob_bytes: usize,
    pub rev_list_blob_reads: usize,
    pub rev_list_tree_reads: usize,
    pub graph_pruned_edges: usize,
    pub graph_visited_nodes: usize,
    pub graph_extra_edges: usize,
    pub patch_worker_pairs: usize,
    pub odb_frontier_visits: usize,
    pub divergence_coverage_positions: usize,
    pub pack_ordered_objects: usize,
    pub pack_order_rewinds: usize,
    pub tracking_config_entries: usize,
    pub decoration_refs: usize,
    pub index_snapshot_bytes: usize,
    pub checked_index_decodes: usize,
    pub packed_refs_reads: usize,
    pub packed_refs_bytes: usize,
    pub blame_tree_scans: usize,
    pub blame_fuzzy_comparisons: usize,
    pub index_lookup_probes: usize,
    pub inspection_commit_reads: usize,
    pub inspection_tree_reads: usize,
    pub inspection_blob_reads: usize,
    pub fsync_file_calls: usize,
    pub fsync_dir_calls: usize,
    pub fsync_full_barriers: usize,
}

std::thread_local! {
    static HOTPATH_COUNTERS: std::cell::Cell<HotpathCounters> =
        const { std::cell::Cell::new(HotpathCounters {
            odb_opens: 0,
            pack_verifies: 0,
            pack_verify_bytes: 0,
            tree_builds: 0,
            tree_hashes: 0,
            add_candidates: 0,
            add_encoded_rows: 0,
            commit_blob_candidates: 0,
            add_merged_rows: 0,
            tree_writes: 0,
            object_reads: 0,
            packed_objects: 0,
            bloom_diffs: 0,
            active_bloom_probes: 0,
            grep_paths: 0,
            compact_stat_rows: 0,
            word_regex_transitions: 0,
            header_lookups: 0,
            pack_headers: 0,
            delta_header_bytes: 0,
            loose_header_probes: 0,
            pack_record_reads: 0,
            pack_catalog_opens: 0,
            odb_commit_reads: 0,
            odb_tree_reads: 0,
            odb_blob_reads: 0,
            streamed_blob_bytes: 0,
            rev_list_blob_reads: 0,
            rev_list_tree_reads: 0,
            graph_pruned_edges: 0,
            graph_visited_nodes: 0,
            graph_extra_edges: 0,
            patch_worker_pairs: 0,
            odb_frontier_visits: 0,
            divergence_coverage_positions: 0,
            pack_ordered_objects: 0,
            pack_order_rewinds: 0,
            tracking_config_entries: 0,
            decoration_refs: 0,
            index_snapshot_bytes: 0,
            checked_index_decodes: 0,
            packed_refs_reads: 0,
            packed_refs_bytes: 0,
            blame_tree_scans: 0,
            blame_fuzzy_comparisons: 0,
            index_lookup_probes: 0,
            inspection_commit_reads: 0,
            inspection_tree_reads: 0,
            inspection_blob_reads: 0,
            fsync_file_calls: 0,
            fsync_dir_calls: 0,
            fsync_full_barriers: 0,
        }) };
}

#[doc(hidden)]
pub fn reset_hotpath_counters() {
    HOTPATH_COUNTERS.set(HotpathCounters::default());
}

#[doc(hidden)]
pub fn hotpath_counters() -> HotpathCounters {
    HOTPATH_COUNTERS.get()
}

pub(crate) fn count_work(update: impl FnOnce(&mut HotpathCounters)) {
    let mut value = HOTPATH_COUNTERS.get();
    update(&mut value);
    HOTPATH_COUNTERS.set(value);
}

/// Add an fsck worker's thread-local counts to the calling thread's.
pub(crate) fn add_scan_work(work: &HotpathCounters) {
    count_work(|total| {
        total.pack_verifies += work.pack_verifies;
        total.pack_verify_bytes += work.pack_verify_bytes;
        total.object_reads += work.object_reads;
        total.pack_record_reads += work.pack_record_reads;
        total.odb_commit_reads += work.odb_commit_reads;
        total.odb_tree_reads += work.odb_tree_reads;
        total.odb_blob_reads += work.odb_blob_reads;
        total.streamed_blob_bytes += work.streamed_blob_bytes;
    });
}

pub(crate) fn bump_pack_record_reads() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_record_reads = v.pack_record_reads.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_pack_catalog_opens() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_catalog_opens = v.pack_catalog_opens.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_index_lookup_probe() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.index_lookup_probes = v.index_lookup_probes.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_inspection_object_read(kind: ObjectKind) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        match kind {
            ObjectKind::Commit => {
                v.inspection_commit_reads = v.inspection_commit_reads.saturating_add(1);
            }
            ObjectKind::Tree => {
                v.inspection_tree_reads = v.inspection_tree_reads.saturating_add(1);
            }
            ObjectKind::Blob => {
                v.inspection_blob_reads = v.inspection_blob_reads.saturating_add(1);
            }
            ObjectKind::Tag => {}
        }
        c.set(v);
    });
}

pub(crate) fn bump_odb_object_read(kind: ObjectKind) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.object_reads += 1;
        match kind {
            ObjectKind::Commit => v.odb_commit_reads = v.odb_commit_reads.saturating_add(1),
            ObjectKind::Tree => v.odb_tree_reads = v.odb_tree_reads.saturating_add(1),
            ObjectKind::Blob => v.odb_blob_reads = v.odb_blob_reads.saturating_add(1),
            ObjectKind::Tag => {}
        }
        c.set(v);
    });
}

pub(crate) fn bump_blame_fuzzy_comparisons(n: usize) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.blame_fuzzy_comparisons = v.blame_fuzzy_comparisons.saturating_add(n);
        c.set(v);
    });
}

pub(crate) fn bump_graph_pruned_edges(n: usize) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.graph_pruned_edges = v.graph_pruned_edges.saturating_add(n);
        c.set(v);
    });
}

pub(crate) fn bump_patch_worker_pair() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.patch_worker_pairs = v.patch_worker_pairs.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_graph_extra_edges(n: usize) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.graph_extra_edges = v.graph_extra_edges.saturating_add(n);
        c.set(v);
    });
}
pub(crate) fn bump_graph_visited_nodes() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.graph_visited_nodes = v.graph_visited_nodes.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_odb_frontier_visits() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.odb_frontier_visits = v.odb_frontier_visits.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_packed_refs_read(bytes: usize) {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.packed_refs_reads = v.packed_refs_reads.saturating_add(1);
        v.packed_refs_bytes = v.packed_refs_bytes.saturating_add(bytes);
        c.set(v);
    });
}

pub(crate) fn bump_blame_tree_scans() {
    HOTPATH_COUNTERS.with(|c| {
        let mut v = c.get();
        v.blame_tree_scans = v.blame_tree_scans.saturating_add(1);
        c.set(v);
    });
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Filesystem(crate::Error),
    Io(std::io::Error),
    Kernel(rgit_kernel::KernelError),
    NotRepository(PathBuf),
    DubiousOwnership(PathBuf),
    UnsupportedFormat(i64),
    UnsupportedExtension(Vec<u8>),
    Unsupported(&'static str),
    Malformed(&'static str),
    /// A stored generation disagrees with the value derived from parent edges.
    GenerationMismatch(&'static str),
    ConfigSyntax(usize),
    Limit(&'static str),
    Checksum(&'static str),
    HashMismatch(Oid),
    Collision,
    MissingObject(Oid),
    Promisor(Oid, Box<crate::transport::Error>),
    MissingRef(Vec<u8>),
    InvalidRef(Vec<u8>),
    RefCycle,
    ReplacementCycle,
    DeltaCycle,
    Inflate(zlib_rs::InflateError),
    UnexpectedKind {
        expected: ObjectKind,
        actual: ObjectKind,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Filesystem(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
            Self::Kernel(err) => write!(f, "invalid Git data: {err:?}"),
            Self::DubiousOwnership(path) => write!(
                f,
                "detected dubious ownership in repository at '{}'",
                path.display()
            ),
            Self::NotRepository(path) => write!(f, "no repository found from {}", path.display()),
            Self::UnsupportedFormat(version) => {
                write!(f, "unsupported repository format {version}")
            }
            Self::UnsupportedExtension(name) => {
                write!(
                    f,
                    "unsupported repository extension {}",
                    name.escape_ascii()
                )
            }
            Self::Unsupported(feature) => write!(f, "unsupported repository capability: {feature}"),
            Self::Malformed(context) | Self::GenerationMismatch(context) => {
                write!(f, "malformed {context}")
            }
            Self::ConfigSyntax(line) => write!(f, "invalid config syntax on line {line}"),
            Self::Limit(resource) => write!(f, "{resource} exceeds the read limit"),
            Self::Checksum(context) => write!(f, "{context} checksum mismatch"),
            Self::HashMismatch(oid) => {
                write!(f, "object does not match {}", crate::ObjectId::from(*oid))
            }
            Self::Collision => f.write_str("SHA-1 collision detected"),
            Self::MissingObject(oid) => {
                write!(f, "missing object {}", crate::ObjectId::from(*oid))
            }
            Self::Promisor(oid, source) => write!(
                f,
                "could not fetch promised object {}: {source}",
                crate::ObjectId::from(*oid)
            ),
            Self::MissingRef(name) => write!(f, "missing reference {}", name.escape_ascii()),
            Self::InvalidRef(name) => write!(f, "invalid reference {}", name.escape_ascii()),
            Self::ReplacementCycle => f.write_str("object replacement cycle"),
            Self::RefCycle => f.write_str("symbolic reference cycle"),
            Self::DeltaCycle => f.write_str("pack delta cycle"),
            Self::Inflate(err) => write!(f, "invalid zlib stream: {}", err.as_str()),
            Self::UnexpectedKind { expected, actual } => {
                write!(f, "expected {expected:?}, found {actual:?}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Filesystem(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Promisor(_, err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

impl From<crate::Error> for Error {
    fn from(err: crate::Error) -> Self {
        Self::Filesystem(err)
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rgit_kernel::KernelError> for Error {
    fn from(err: rgit_kernel::KernelError) -> Self {
        Self::Kernel(err)
    }
}

pub(crate) fn read_optional(
    anchor: &Anchor,
    path: &[u8],
    limit: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let (file, meta) = match anchor.open_read(path) {
        Ok(entry) => entry,
        Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    if meta.len > limit as u64 {
        return Err(Error::Limit("repository file size"));
    }
    let mut bytes = Vec::with_capacity(meta.len as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::Limit("repository file size"));
    }
    Ok(Some(bytes))
}

/// Read a per-directory metadata file such as `.gitignore`. A missing parent,
/// or one replaced by a file, holds no rules, as for C Git. A symbolic-link
/// parent is still refused.
pub(crate) fn read_directory_file(
    worktree: &Anchor,
    name: &[u8],
    budget: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let parent = name
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&[][..], |end| &name[..end]);
    if !parent.is_empty() {
        match worktree.lstat(parent) {
            // Only a missing parent or one replaced by a regular file holds
            // no rules. Directories are read, and links or reparse points
            // (Windows junctions report `Other`) stay refused by the
            // anchored open below.
            Ok(None) => return Ok(None),
            Ok(Some(meta)) if matches!(meta.kind, crate::fsx::Kind::File { .. }) => {
                return Ok(None);
            }
            Ok(Some(_)) => {}
            Err(crate::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
    }
    read_optional(worktree, name, budget)
}

fn oid_from_hex(kind: HashKind, hex: &[u8]) -> Result<Oid, Error> {
    let oid = Oid::from_hex(hex)?;
    if oid.kind() != kind {
        return Err(Error::Malformed("object ID for this repository"));
    }
    Ok(oid)
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn byte_names_render_as_content_instead_of_iterator_debug() {
        assert_eq!(
            Error::UnsupportedExtension(b"refstorage".to_vec()).to_string(),
            "unsupported repository extension refstorage"
        );
        assert_eq!(
            Error::MissingRef(b"refs/heads/non\xffutf8".to_vec()).to_string(),
            "missing reference refs/heads/non\\xffutf8"
        );
        assert_eq!(
            Error::InvalidRef(b"bad\nref".to_vec()).to_string(),
            "invalid reference bad\\nref"
        );
    }
}
