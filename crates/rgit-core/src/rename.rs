//! Pair additions and deletions with deterministic, bounded content matching.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::{Error, IndexEntry, ObjectId, ObjectKind, inspection::InspectionObjects};

const SEEDS: usize = 32;
const POSTINGS: usize = 8;
const CANDIDATES: usize = 16;
/// Git's similarity scale. The printed percentage is `score / 600`.
const MAX_SCORE: u32 = 60_000;
/// Git keeps this many candidate sources for each destination.
const SLOTS: usize = 4;
/// Number of span fingerprint buckets used by Git's content similarity hash.
const BUCKETS: usize = 107_927;
/// Files smaller than this sort spans in a small scratch vector instead of
/// touching the dense bucket table.
const SMALL_SPAN_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub from: Vec<u8>,
    pub score: u8,
}

#[derive(Clone)]
struct Signature {
    /// Sorted unique `(bucket, total_bytes)` pairs for cache-local intersection.
    chunks: Vec<(u32, u32)>,
    size: usize,
    /// Bytes in `chunks`, which leave out the CR of a CRLF in text.
    counted: usize,
}

/// Reusable per-thread scratch space for building [`Signature`]s without
/// allocating a `BTreeMap` per blob.
#[derive(Default)]
struct SpanScratch {
    counts: Vec<u32>,
    dirty: Vec<u32>,
    small: Vec<(u32, u32)>,
}

/// Split content into spans, a line or 64 bytes of a longer one, and pass on
/// each span's fingerprint and length.
#[inline]
fn spans(mut bytes: &[u8], mut each: impl FnMut(u32, usize)) {
    const SPAN: usize = 64;
    let text = !crate::diff_options::is_binary(bytes, b"");
    while !bytes.is_empty() {
        // Git compares text lines without the CR before their LF, which
        // does not count toward the length of the span.
        let limit = bytes.len().min(SPAN + 1);
        let newline = bytes[..limit].iter().position(|&byte| byte == b'\n');
        let line = newline.map(|end| {
            let cr = text && end > 0 && bytes[end - 1] == b'\r';
            (end + 1, end - usize::from(cr))
        });
        let (used, kept, has_lf) = match line {
            Some((used, kept)) if kept < SPAN => (used, kept, true),
            _ => {
                let span = bytes.len().min(SPAN);
                (span, span, false)
            }
        };
        // Git counts bytes by span bucket, including collisions. Rotate
        // across both words, but don't carry a byte addition into the
        // high word. The final mix also wraps at 32 bits (PWR-1087).
        let mut fingerprint = 0_u64;
        for &byte in &bytes[..kept] {
            let rotated = fingerprint.rotate_left(7);
            let low = (rotated as u32).wrapping_add(u32::from(byte));
            fingerprint = (rotated & 0xffff_ffff_0000_0000) | u64::from(low);
        }
        if has_lf {
            let rotated = fingerprint.rotate_left(7);
            let low = (rotated as u32).wrapping_add(u32::from(b'\n'));
            fingerprint = (rotated & 0xffff_ffff_0000_0000) | u64::from(low);
        }
        let high = (fingerprint >> 32) as u32;
        let bucket = (fingerprint as u32).wrapping_add(high.wrapping_mul(97)) % (BUCKETS as u32);
        each(bucket, kept + usize::from(has_lf));
        bytes = &bytes[used..];
    }
}

/// Similarity on Git's scale of files that share `common` bytes. A pair
/// whose sizes alone rule out `minimum` scores zero, which ranks it below
/// any pair sharing content.
#[inline]
fn scaled(common: impl FnOnce() -> usize, sizes: [usize; 2], minimum: u32) -> u32 {
    let larger = sizes[0].max(sizes[1]) as u128;
    let gap = sizes[0].abs_diff(sizes[1]) as u128;
    let scale = u128::from(MAX_SCORE);
    if larger == 0 || gap * scale > larger * u128::from(MAX_SCORE.saturating_sub(minimum)) {
        return 0;
    }
    (common() as u128 * scale / larger) as u32
}

#[inline]
fn size_bounds(size: usize, minimum: u32) -> (usize, usize) {
    if minimum == 0 {
        return (0, usize::MAX);
    }
    let sz = size as u128;
    let min = u128::from(minimum);
    let scale = u128::from(MAX_SCORE);
    let lo = (sz * min).div_ceil(scale) as usize;
    let hi = usize::try_from(sz * scale / min).unwrap_or(usize::MAX);
    (lo, hi)
}

#[inline]
fn min_common_needed(size_a: usize, size_b: usize, minimum: u32) -> usize {
    let larger = size_a.max(size_b) as u128;
    (larger * u128::from(minimum)).div_ceil(u128::from(MAX_SCORE)) as usize
}

impl Signature {
    fn new(bytes: &[u8]) -> Self {
        let mut scratch = SpanScratch::default();
        Self::new_with_scratch(bytes, &mut scratch)
    }

    fn new_with_scratch(bytes: &[u8], scratch: &mut SpanScratch) -> Self {
        let mut counted = 0usize;
        if bytes.len() < SMALL_SPAN_BYTES {
            scratch.small.clear();
            spans(bytes, |key, length| {
                scratch.small.push((key, length as u32));
                counted += length;
            });
            scratch.small.sort_unstable_by_key(|&(key, _)| key);
            let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(scratch.small.len());
            for &(key, len) in &scratch.small {
                if let Some(last) = chunks.last_mut()
                    && last.0 == key
                {
                    last.1 = last.1.saturating_add(len);
                } else {
                    chunks.push((key, len));
                }
            }
            return Self {
                chunks,
                size: bytes.len(),
                counted,
            };
        }
        if scratch.counts.len() != BUCKETS {
            scratch.counts.resize(BUCKETS, 0);
        }
        scratch.dirty.clear();
        spans(bytes, |key, length| {
            let slot = &mut scratch.counts[key as usize];
            if *slot == 0 {
                scratch.dirty.push(key);
            }
            *slot = slot.saturating_add(length.min(u32::MAX as usize) as u32);
            counted += length;
        });
        scratch.dirty.sort_unstable();
        let mut chunks = Vec::with_capacity(scratch.dirty.len());
        for &key in &scratch.dirty {
            let slot = &mut scratch.counts[key as usize];
            chunks.push((key, *slot));
            *slot = 0;
        }
        scratch.dirty.clear();
        Self {
            chunks,
            size: bytes.len(),
            counted,
        }
    }

    fn seeds(&self) -> impl Iterator<Item = &u32> {
        self.chunks.iter().take(SEEDS).map(|(key, _)| key)
    }

    fn common_bytes(&self, other: &Self) -> usize {
        let (a, b) = (self.chunks.as_slice(), other.chunks.as_slice());
        let (mut i, mut j, mut common) = (0, 0, 0usize);
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    common += a[i].1.min(b[j].1) as usize;
                    i += 1;
                    j += 1;
                }
            }
        }
        common
    }

    fn similarity(&self, other: &Self) -> u8 {
        let size = self.size.max(other.size);
        (100 * self.common_bytes(other) as u128 / size.max(1) as u128) as u8
    }

    /// Similarity on Git's scale, or zero if the sizes rule out `minimum`.
    fn score(&self, other: &Self, minimum: u32) -> u32 {
        scaled(
            || self.common_bytes(other),
            [self.size, other.size],
            minimum,
        )
    }
}

/// A file compared with many possible sources, holding none of them.
pub(crate) struct Destination {
    /// Bytes per fingerprint, and how many the source numbered last still
    /// leaves unmatched.
    chunks: HashMap<u32, (usize, usize, usize)>,
    size: usize,
    sources: usize,
}

impl Destination {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let mut chunks: HashMap<_, (usize, usize, usize)> = HashMap::new();
        spans(bytes, |key, length| {
            chunks.entry(key).or_default().0 += length;
        });
        Self {
            chunks,
            size: bytes.len(),
            sources: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn sources(&self) -> usize {
        self.sources
    }

    /// Similarity on Git's scale, or zero if the sizes rule out `threshold`.
    pub(crate) fn score(&mut self, source: &[u8], threshold: u8) -> u32 {
        let minimum = u32::from(threshold) * (MAX_SCORE / 100);
        self.sources += 1;
        let common = || {
            let mut common = 0;
            spans(source, |key, length| {
                if let Some((bytes, left, last)) = self.chunks.get_mut(&key) {
                    if *last != self.sources {
                        (*left, *last) = (*bytes, self.sources);
                    }
                    let shared = length.min(*left);
                    *left -= shared;
                    common += shared;
                }
            });
            common
        };
        scaled(common, [self.size, source.len()], minimum)
    }
}

/// The source that Git pairs with the file at `path`. `sources` lists every
/// file in path order with its score and whether it was removed. They all
/// compete for the candidate slots. A removed file then wins over the others.
pub(crate) fn best_source(
    path: &[u8],
    sources: &[(&IndexEntry, u32, bool)],
    threshold: u8,
) -> Option<Rename> {
    let minimum = (u32::from(threshold) * (MAX_SCORE / 100)).max(1);
    let offers = sources
        .iter()
        .map(|(entry, score, _)| (*score, basename(&entry.path) == basename(path)));
    candidate_slots(offers)
        .into_iter()
        .flatten()
        .filter(|&(score, ..)| score >= minimum)
        .min_by_key(|&(score, same_name, index)| {
            std::cmp::Reverse((sources[index].2, score, same_name))
        })
        .map(|(score, _, index)| Rename {
            from: sources[index].0.path.clone(),
            score: (score / (MAX_SCORE / 100)) as u8,
        })
}

/// The source with the same content that Git pairs with `added`. `sources`
/// lists every file and `removed` those that are gone.
pub(crate) fn exact_source(
    removed: &[&IndexEntry],
    sources: &[&IndexEntry],
    added: &IndexEntry,
) -> Option<Rename> {
    pair_exact(removed, &[added], Some(sources))
        .1
        .remove(&added.path)
}

/// One source in a destination's candidate slots: its score, whether it
/// shares the destination's basename, and its position among the offers.
type Slot = (u32, bool, usize);

/// Replays Git's candidate slots for one destination. Sources are offered in
/// path order. Each takes the worst slot, the first of equals with empty
/// slots worst of all, only when it is strictly better. Git pairs equal
/// candidates in slot order, so the result decides ties.
fn candidate_slots(offers: impl IntoIterator<Item = (u32, bool)>) -> [Option<Slot>; SLOTS] {
    let mut slots: [Option<Slot>; SLOTS] = [None; SLOTS];
    let key = |slot: &Option<Slot>| slot.map(|(score, same_name, _)| (score, same_name));
    for (offer, (score, same_name)) in offers.into_iter().enumerate() {
        let mut worst = 0;
        for index in 1..SLOTS {
            if key(&slots[index]) < key(&slots[worst]) {
                worst = index;
            }
        }
        if key(&slots[worst]) < Some((score, same_name)) {
            slots[worst] = Some((score, same_name, offer));
        }
    }
    slots
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}

fn file_type(entry: &IndexEntry) -> u32 {
    entry.mode & 0o170000
}

pub(crate) const DEFAULT_DIFF_LIMIT: usize = 1000;

/// The limit applies only to the exhaustive pass, after exact matches and
/// unambiguous basename matches. Zero requests an unlimited search.
#[derive(Clone, Copy)]
pub(crate) struct Limit {
    maximum: usize,
    pub warning: RenameWarning,
    // Only --find-copies-harder can retry with changed paths alone.
    modified_sources: Option<usize>,
}

/// The largest candidate set seen across parent comparisons. A fully
/// skipped search takes precedence over a search restricted to changes.
#[derive(Clone, Copy, Default)]
pub struct RenameWarning {
    pub needed: usize,
    pub modified_only: bool,
    /// Combined parent comparisons enforce the limit but Git does not
    /// print a diagnostic for those matrices.
    pub combined_needed: usize,
}

impl RenameWarning {
    pub fn include(&mut self, other: Self) {
        self.combined_needed = self.combined_needed.max(other.combined_needed);
        if other.needed != 0 {
            self.modified_only = (self.needed == 0 || self.modified_only) && other.modified_only;
            self.needed = self.needed.max(other.needed);
        }
    }
}

impl Limit {
    pub fn new(maximum: usize) -> Self {
        Self {
            maximum,
            warning: RenameWarning::default(),
            modified_sources: None,
        }
    }

    fn exceeded(&mut self, sources: usize, destinations: usize) -> bool {
        let fits = |n: usize| {
            self.maximum == 0 || n as u128 * destinations as u128 <= (self.maximum as u128).pow(2)
        };
        if fits(sources) {
            return false;
        }
        self.warning = RenameWarning {
            needed: sources.max(destinations),
            modified_only: self.modified_sources.is_some_and(fits),
            combined_needed: 0,
        };
        if let Some(mut current) = HISTORY_LIMIT.get() {
            current.warning.include(self.warning);
            HISTORY_LIMIT.set(Some(current));
        }
        !self.warning.modified_only
    }
}

// A synchronous history walk may classify many parent pairs through both
// lightweight and full diffs. Restore the enclosing policy even on unwind.
thread_local! {
    static HISTORY_LIMIT: std::cell::Cell<Option<Limit>> = const { std::cell::Cell::new(None) };
}

#[cfg(unix)]
pub(crate) fn include_history_warning(warning: RenameWarning) {
    if let Some(mut current) = HISTORY_LIMIT.get() {
        current.warning.include(warning);
        HISTORY_LIMIT.set(Some(current));
    }
}

impl crate::SimilarityOptions {
    pub(crate) fn combined_comparisons<T>(
        self,
        walk: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let (result, warning) = self.with_rename_warnings(walk)?;
        if let Some(mut current) = HISTORY_LIMIT.get() {
            current.warning.combined_needed = current.warning.combined_needed.max(warning.needed);
            HISTORY_LIMIT.set(Some(current));
        }
        Ok(result)
    }

    /// Collect the largest recommendation across synchronous diffs.
    /// Nested reports return their own warnings to their caller.
    pub fn with_rename_warnings<T, E>(
        self,
        walk: impl FnOnce() -> Result<T, E>,
    ) -> Result<(T, RenameWarning), E> {
        struct Restore(Option<Limit>);
        impl Drop for Restore {
            fn drop(&mut self) {
                HISTORY_LIMIT.set(self.0);
            }
        }
        let limit = Limit::new(self.rename_limit.unwrap_or(DEFAULT_DIFF_LIMIT));
        let _restore = Restore(HISTORY_LIMIT.replace(Some(limit)));
        let result = walk()?;
        Ok((
            result,
            HISTORY_LIMIT.get().map(|l| l.warning).unwrap_or_default(),
        ))
    }
}

pub(crate) fn detect(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let mut limit = Limit::new(HISTORY_LIMIT.get().map_or(0, |l| l.maximum));
    Ok(detect_with_work(
        removed,
        added,
        threshold,
        Mode::Plain,
        &mut limit,
        read_blob,
    )?
    .0)
}

/// Pairs renames for a merge, to which only `relevant` sources matter.
pub(crate) fn detect_merge(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    relevant: impl Fn(&IndexEntry) -> bool,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let mode = Mode::Merge(&relevant);
    Ok(detect_with_work(
        removed,
        added,
        threshold,
        mode,
        &mut Limit::new(0),
        read_blob,
    )?
    .0)
}

/// Pairs renames for `diff`, `status` and blame.
pub(crate) fn detect_diff(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    detect_limited(
        removed,
        added,
        threshold,
        mode,
        &mut Limit::new(DEFAULT_DIFF_LIMIT),
        read_blob,
    )
}

pub(crate) fn detect_limited(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    limit: &mut Limit,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(removed, added, threshold, mode, limit, read_blob)?.0)
}

/// Like [`detect_limited`], reading regular-file blobs directly from `objects`
/// in parallel and deduplicating identical content hashes.
type OdbBlobLoader<'a> = BlobLoader<'a, fn(&IndexEntry) -> Result<Vec<u8>, Error>>;

pub(crate) fn detect_limited_odb(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    limit: &mut Limit,
    objects: &mut InspectionObjects,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let mut loader: OdbBlobLoader<'_> = BlobLoader::Odb {
        objects,
        cache: HashMap::new(),
    };
    Ok(detect_core(removed, added, threshold, mode, limit, &mut loader)?.0)
}

pub(crate) fn copies(
    sources: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(
        sources,
        added,
        threshold,
        Mode::Copies,
        &mut Limit::new(0),
        read_blob,
    )?
    .0)
}

/// Like [`copies`], reading regular-file blobs directly from `objects` in
/// parallel and deduplicating identical content hashes.
pub(crate) fn copies_odb(
    sources: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    objects: &mut InspectionObjects,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let mut loader: OdbBlobLoader<'_> = BlobLoader::Odb {
        objects,
        cache: HashMap::new(),
    };
    Ok(detect_core(
        sources,
        added,
        threshold,
        Mode::Copies,
        &mut Limit::new(0),
        &mut loader,
    )?
    .0)
}

/// Whether files of these sizes can still reach the similarity `threshold`.
pub(crate) fn sizes_allow(a: u64, b: u64, threshold: u8) -> bool {
    let shared = 100 - u128::from(threshold.min(100));
    u128::from(a.abs_diff(b)) * 100 <= u128::from(a.max(b)) * shared
}

/// Bytes removed from `old` plus bytes added in `new`, whatever their order.
pub(crate) fn changed_bytes(old: &[u8], new: &[u8]) -> usize {
    let (old, new) = (Signature::new(old), Signature::new(new));
    let common = old.common_bytes(&new);
    (old.size - common) + (new.counted - common)
}

pub(crate) fn rewrite_scores(old: &[u8], new: &[u8]) -> Option<(u8, u8)> {
    if old.is_empty() || old.len().max(new.len()) < 400 {
        return None;
    }
    let old = Signature::new(old);
    let new = Signature::new(new);
    let common = old.common_bytes(&new);
    let deleted = old.size - common;
    let changed = deleted.saturating_add(new.counted - common);
    let score = |value, total| (100 * value as u128 / total as u128).min(100) as u8;
    Some((
        score(changed, old.size.max(new.size)),
        score(deleted, old.size),
    ))
}

#[derive(Clone, Copy)]
pub(crate) enum Mode<'a> {
    /// Pair each source once. Equal candidates keep path order.
    Plain,
    /// Like [`Mode::Plain`] for a merge. A source for which this is false
    /// matters only if it moved unchanged, so its content is never read.
    Merge(&'a dyn Fn(&IndexEntry) -> bool),
    /// `diff` renames: pair each source once, with Git's candidate slots.
    Renames,
    /// `diff -B` renames once a file was broken. A shared basename earns no
    /// early match. This lists `removed` and every broken file, since those
    /// that cannot be renamed still hold candidate slots.
    Rewrites(&'a [&'a IndexEntry]),
    /// `diff` renames when copies are also wanted, with every source.
    WithCopies(&'a [&'a IndexEntry]),
    /// The complete set for exact copies and the reduced offer for retries.
    Harder(&'a [&'a IndexEntry], &'a [&'a IndexEntry]),
    /// `diff` copies: sources are reusable, with Git's candidate slots.
    Copies,
}

/// Pair each destination, in path order, whose content some source has.
/// Git prefers a source with the same basename and then the first by path.
///
/// `copy_sources` lists every source when copies are wanted. Any of them can
/// then serve twice: being free and having the same basename count the same.
/// A source that is not `removed` stays where it is, so it is never free.
fn pair_exact(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    copy_sources: Option<&[&IndexEntry]>,
) -> (BTreeSet<usize>, BTreeMap<Vec<u8>, Rename>) {
    struct Twins {
        first: usize,
        /// Inline first free source to avoid allocating a `VecDeque` for the
        /// overwhelming majority of unique-content blobs.
        free_first: Option<usize>,
        free_rest: VecDeque<usize>,
    }
    impl Twins {
        fn new(first: usize) -> Self {
            Self {
                first,
                free_first: None,
                free_rest: VecDeque::new(),
            }
        }
        fn push_free(&mut self, index: usize) {
            if self.free_first.is_none() {
                self.free_first = Some(index);
            } else {
                self.free_rest.push_back(index);
            }
        }
        fn front_free(&mut self, taken: &[bool]) -> Option<usize> {
            while let Some(index) = self.free_first {
                if !taken[index] {
                    return Some(index);
                }
                self.free_first = self.free_rest.pop_front();
            }
            None
        }
    }
    let gone: Option<HashMap<&[u8], usize>> = copy_sources.map(|_| {
        removed
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.path.as_slice(), index))
            .collect()
    });
    let all = copy_sources.unwrap_or(removed);
    type TwinKey<'a> = ((ObjectId, u32), Option<&'a [u8]>);
    let mut twins: HashMap<TwinKey<'_>, Twins> = HashMap::with_capacity(all.len() * 2);
    for (index, entry) in all.iter().enumerate() {
        let content = (entry.id, file_type(entry));
        let is_gone = gone
            .as_ref()
            .is_none_or(|map| map.contains_key(entry.path.as_slice()));
        for key in [(content, None), (content, Some(basename(&entry.path)))] {
            let entry_twins = twins.entry(key).or_insert_with(|| Twins::new(index));
            if is_gone {
                entry_twins.push_free(index);
            }
        }
    }
    let mut taken = vec![false; all.len()];
    let mut used = BTreeSet::new();
    let mut paired = BTreeMap::new();
    for entry in added {
        let content = (entry.id, file_type(entry));
        let mut look = |name| {
            let entry_twins = twins.get_mut(&(content, name))?;
            Some((entry_twins.first, entry_twins.front_free(&taken)))
        };
        let Some((first, free)) = look(None) else {
            continue;
        };
        let source = match look(Some(basename(&entry.path))) {
            Some((_, Some(both))) => both,
            _ if copy_sources.is_none() => match free {
                Some(free) => free,
                None => continue,
            },
            Some((named, None)) => free.map_or(named, |free| free.min(named)),
            None => free.unwrap_or(first),
        };
        taken[source] = true;
        if let Some(gone) = &gone {
            used.extend(gone.get(all[source].path.as_slice()));
        } else {
            used.insert(source);
        }
        paired.insert(
            entry.path.clone(),
            Rename {
                from: all[source].path.clone(),
                score: 100,
            },
        );
    }
    (used, paired)
}

enum BlobLoader<'a, F> {
    Sequential {
        read: F,
        scratch: SpanScratch,
    },
    Odb {
        objects: &'a mut InspectionObjects,
        cache: HashMap<ObjectId, Signature>,
    },
}

impl<F: FnMut(&IndexEntry) -> Result<Vec<u8>, Error>> BlobLoader<'_, F> {
    fn is_odb(&self) -> bool {
        matches!(self, Self::Odb { .. })
    }

    fn load_one(&mut self, entry: &IndexEntry) -> Result<Signature, Error> {
        match self {
            Self::Sequential { read, scratch } => {
                let bytes = read(entry)?;
                Ok(Signature::new_with_scratch(&bytes, scratch))
            }
            Self::Odb { objects, cache } => {
                if !entry.id.is_null()
                    && let Some(sig) = cache.get(&entry.id)
                {
                    return Ok(sig.clone());
                }
                let (actual, data) = objects.read(entry.id)?;
                if actual != ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual,
                    });
                }
                let mut scratch = SpanScratch::default();
                let sig = Signature::new_with_scratch(&data, &mut scratch);
                if !entry.id.is_null() {
                    cache.insert(entry.id, sig.clone());
                }
                Ok(sig)
            }
        }
    }

    /// Pre-populate the ODB signature cache in parallel for all unique regular
    /// blobs in `entries`. No-op for sequential closures (whose `ObjectId`s may
    /// be synthetic or null).
    fn prefetch_odb(&mut self, entries: &[&IndexEntry]) -> Result<(), Error> {
        let Self::Odb { objects, cache } = self else {
            return Ok(());
        };
        let mut missing = Vec::new();
        let mut seen = HashMap::<ObjectId, ()>::new();
        for entry in entries {
            if file_type(entry) != 0o100000 || entry.id.is_null() || cache.contains_key(&entry.id) {
                continue;
            }
            if seen.insert(entry.id, ()).is_none() {
                missing.push(entry.id);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        #[cfg(unix)]
        if missing.len() >= 32 {
            objects.prepare_parallel_reads(missing.len().saturating_mul(4).max(4096));
            let lanes = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min((missing.len() / 16).max(1));
            if lanes > 1 {
                let chunk_size = (missing.len() / (lanes * 4)).clamp(8, 64);
                let chunks: Vec<&[ObjectId]> = missing.chunks(chunk_size).collect();
                let next_chunk = std::sync::atomic::AtomicUsize::new(0);
                let active_lanes = lanes.min(chunks.len());
                let worker_count = active_lanes.saturating_sub(1);
                let io = crate::fsx::current_io_scope();
                let results: Vec<std::sync::Mutex<Vec<(ObjectId, Signature)>>> = (0..active_lanes)
                    .map(|_| std::sync::Mutex::new(Vec::new()))
                    .collect();
                let run_lane = |lane: usize, reader: &mut InspectionObjects| -> Result<(), Error> {
                    let mut scratch = SpanScratch::default();
                    let mut local = Vec::new();
                    loop {
                        let idx = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(chunk) = chunks.get(idx) else {
                            break;
                        };
                        for &id in *chunk {
                            let (actual, data) = reader.read(id)?;
                            if actual != ObjectKind::Blob {
                                return Err(Error::UnexpectedKind {
                                    expected: ObjectKind::Blob,
                                    actual,
                                });
                            }
                            local.push((id, Signature::new_with_scratch(&data, &mut scratch)));
                        }
                    }
                    *results[lane]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = local;
                    Ok(())
                };
                std::thread::scope(|scope| -> Result<(), Error> {
                    let mut readers = Vec::with_capacity(worker_count);
                    for _ in 0..worker_count {
                        let Some(mut reader) = objects.history_reader() else {
                            break;
                        };
                        reader.expect_long_walk();
                        reader.set_delta_cache_limit(4 * 1024 * 1024);
                        readers.push(reader);
                    }
                    let mut handles = Vec::with_capacity(readers.len());
                    for (idx, mut reader) in readers.into_iter().enumerate() {
                        let lane = idx + 1;
                        let io = io.clone();
                        let run_lane = &run_lane;
                        handles.push(std::thread::Builder::new().spawn_scoped(
                            scope,
                            move || -> Result<crate::store::HotpathCounters, Error> {
                                let _guard = crate::fsx::enter_io_scope(io);
                                run_lane(lane, &mut reader)?;
                                Ok(crate::store::hotpath_counters())
                            },
                        )?);
                    }
                    let main_res = run_lane(0, objects);
                    let mut worker_err = None;
                    for handle in handles {
                        match handle
                            .join()
                            .map_err(|_| crate::inspection::store_corrupt("rename worker failed"))?
                        {
                            Ok(counts) => {
                                crate::store::add_scan_work(&counts);
                                crate::store::count_work(|work| {
                                    work.pack_catalog_opens += counts.pack_catalog_opens;
                                });
                            }
                            Err(err) => {
                                if worker_err.is_none() {
                                    worker_err = Some(err);
                                }
                            }
                        }
                    }
                    main_res?;
                    if let Some(err) = worker_err {
                        return Err(err);
                    }
                    Ok(())
                })?;
                cache.reserve(missing.len());
                for slot in results {
                    for (id, sig) in slot
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                    {
                        cache.insert(id, sig);
                    }
                }
                return Ok(());
            }
        }
        let mut scratch = SpanScratch::default();
        cache.reserve(missing.len());
        for id in missing {
            let (actual, data) = objects.read(id)?;
            if actual != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual,
                });
            }
            cache.insert(id, Signature::new_with_scratch(&data, &mut scratch));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Posting {
    size: u32,
    unique: u32,
    bytes: u32,
}

/// Cache-local Compressed Sparse Row inverted index over unique source
/// signatures, sorted by source size within each fingerprint bucket.
struct SourceIndex {
    offsets: Vec<u32>,
    postings: Vec<Posting>,
}

impl SourceIndex {
    fn build(unique_sigs: &[Signature]) -> Self {
        let mut counts = vec![0u32; BUCKETS];
        let mut total = 0usize;
        for sig in unique_sigs {
            total += sig.chunks.len();
            for &(bucket, _) in &sig.chunks {
                counts[bucket as usize] += 1;
            }
        }
        let mut offsets = Vec::with_capacity(BUCKETS + 1);
        let mut sum = 0u32;
        for &c in &counts {
            offsets.push(sum);
            sum += c;
        }
        offsets.push(sum);
        let mut cursor = offsets[..BUCKETS].to_vec();
        let mut postings = vec![
            Posting {
                size: 0,
                unique: 0,
                bytes: 0,
            };
            total
        ];
        for (unique, sig) in unique_sigs.iter().enumerate() {
            let size = sig.size.min(u32::MAX as usize) as u32;
            let unique = unique as u32;
            for &(bucket, bytes) in &sig.chunks {
                let pos = cursor[bucket as usize] as usize;
                postings[pos] = Posting {
                    size,
                    unique,
                    bytes,
                };
                cursor[bucket as usize] = (pos + 1) as u32;
            }
        }
        for bucket in 0..BUCKETS {
            let start = offsets[bucket] as usize;
            let end = offsets[bucket + 1] as usize;
            if end - start > 1 {
                postings[start..end].sort_unstable_by_key(|p| p.size);
            }
        }
        Self { offsets, postings }
    }

    #[inline]
    fn bucket_range(&self, bucket: u32, min_size: u32, max_size: u32) -> (usize, usize) {
        let start = self.offsets[bucket as usize] as usize;
        let end = self.offsets[bucket as usize + 1] as usize;
        let slice = &self.postings[start..end];
        let lo = slice.partition_point(|p| p.size < min_size);
        let hi = lo + slice[lo..].partition_point(|p| p.size <= max_size);
        (start + lo, start + hi)
    }
}

struct MatchScratch {
    acc: Vec<u32>,
    touched: Vec<u32>,
    dense: Vec<u32>,
    unique_scores: Vec<u32>,
    slices: Vec<(usize, usize, usize, u32, u32)>,
    survivors: Vec<u32>,
    top_ge_min: Vec<(usize, u32)>,
    expanded: Vec<(std::cmp::Reverse<u32>, bool, usize)>,
}

impl MatchScratch {
    fn new(unique_count: usize) -> Self {
        Self {
            acc: vec![0; unique_count],
            touched: Vec::new(),
            dense: Vec::new(),
            unique_scores: Vec::new(),
            slices: Vec::new(),
            survivors: Vec::new(),
            top_ge_min: Vec::new(),
            expanded: Vec::new(),
        }
    }
}

type MatchRow = (std::cmp::Reverse<u32>, bool, [usize; 2], (usize, usize, u8));

struct SlottedContext<'a> {
    index: &'a SourceIndex,
    unique_sigs: &'a [Signature],
    unique_to_offers: &'a [Vec<usize>],
    offer_to_unique: &'a [Option<usize>],
    offered: &'a [(Option<usize>, &'a IndexEntry)],
    minimum: u32,
}

/// Score one destination against every offered source with exact Git 4-slot
/// semantics. Uses exact WAND upper-bound pruning to find all sources with
/// `score >= minimum`, and replays `candidate_slots` over all offers only when
/// top-4 ties exist.
fn score_slotted_destination(
    ctx: &SlottedContext<'_>,
    destination: usize,
    dest_entry: &IndexEntry,
    dest_sig: &Signature,
    scratch: &mut MatchScratch,
    out: &mut Vec<MatchRow>,
) -> usize {
    let mut work = 0usize;
    let dest_bn = basename(&dest_entry.path);
    let sz_d = dest_sig.size;
    let minimum = ctx.minimum;

    let mut replay_slots = |scratch: &mut MatchScratch, work: &mut usize| {
        let (min_size, max_size) = size_bounds(sz_d, minimum);
        if scratch.dense.len() != BUCKETS {
            scratch.dense.resize(BUCKETS, 0);
        }
        let dense = &mut scratch.dense;
        for &(bucket, bytes) in &dest_sig.chunks {
            dense[bucket as usize] = bytes;
        }
        scratch.unique_scores.resize(ctx.unique_sigs.len(), 0);
        for (u, sig) in ctx.unique_sigs.iter().enumerate() {
            if (min_size..=max_size).contains(&sig.size) {
                let mut common = 0usize;
                for &(bucket, s_bytes) in &sig.chunks {
                    let d_bytes = dense[bucket as usize];
                    if d_bytes != 0 {
                        common += d_bytes.min(s_bytes) as usize;
                    }
                }
                *work += sig.chunks.len() + 1;
                scratch.unique_scores[u] = scaled(|| common, [sig.size, sz_d], minimum);
            } else {
                scratch.unique_scores[u] = 0;
            }
        }
        for &(bucket, _) in &dest_sig.chunks {
            dense[bucket as usize] = 0;
        }
        let offers = ctx.offered.iter().enumerate().map(|(offer, (_, source))| {
            let score = ctx.offer_to_unique[offer].map_or(0, |u| scratch.unique_scores[u]);
            (score, basename(&source.path) == dest_bn)
        });
        let mut rank = 0usize;
        for slot in candidate_slots(offers).into_iter().flatten() {
            let (score, same_name, offer) = slot;
            if score >= minimum
                && let Some(pairable_src) = ctx.offered[offer].0
            {
                let percent = (score / (MAX_SCORE / 100)) as u8;
                out.push((
                    std::cmp::Reverse(score),
                    !same_name,
                    [destination, rank],
                    (pairable_src, destination, percent),
                ));
                rank += 1;
            }
        }
    };

    if minimum == 0 {
        replay_slots(scratch, &mut work);
        return work;
    }

    let (min_size, max_size) = size_bounds(sz_d, minimum);
    let min_size_u32 = min_size.min(u32::MAX as usize) as u32;
    let max_size_u32 = max_size.min(u32::MAX as usize) as u32;
    let min_common_global = min_common_needed(sz_d, sz_d, minimum);

    scratch.slices.clear();
    let mut remaining = 0usize;
    for &(bucket, d_bytes) in &dest_sig.chunks {
        let (lo, hi) = ctx.index.bucket_range(bucket, min_size_u32, max_size_u32);
        if lo < hi {
            scratch.slices.push((hi - lo, lo, hi, bucket, d_bytes));
            remaining += d_bytes as usize;
        }
    }
    if remaining < min_common_global {
        return work;
    }
    // Rarest chunks first: once `remaining < min_common_global`, no untouched
    // source can ever reach `minimum`, so heavy boilerplate buckets are only
    // checked against already-touched survivors.
    scratch.slices.sort_unstable_by_key(|&(len, ..)| len);

    scratch.touched.clear();
    let mut split_idx = 0usize;
    while split_idx < scratch.slices.len() && remaining >= min_common_global {
        let (len, lo, hi, _, d_bytes) = scratch.slices[split_idx];
        work += len;
        for p in &ctx.index.postings[lo..hi] {
            let u = p.unique as usize;
            let prev = scratch.acc[u];
            if prev == 0 {
                scratch.touched.push(p.unique);
            }
            scratch.acc[u] = prev + d_bytes.min(p.bytes);
        }
        remaining -= d_bytes as usize;
        split_idx += 1;
    }

    scratch.top_ge_min.clear();
    if split_idx < scratch.slices.len() {
        scratch.survivors.clear();
        for &u_u32 in &scratch.touched {
            let u = u_u32 as usize;
            let sig = &ctx.unique_sigs[u];
            if (min_size..=max_size).contains(&sig.size)
                && scratch.acc[u] as usize + remaining >= min_common_needed(sig.size, sz_d, minimum)
            {
                scratch.survivors.push(u_u32);
            }
        }
        if !scratch.survivors.is_empty() {
            if scratch.dense.len() != BUCKETS {
                scratch.dense.resize(BUCKETS, 0);
            }
            let dense = &mut scratch.dense;
            for &(_, _, _, bucket, d_bytes) in &scratch.slices[split_idx..] {
                dense[bucket as usize] = d_bytes;
            }
            for &u_u32 in &scratch.survivors {
                let u = u_u32 as usize;
                let sig = &ctx.unique_sigs[u];
                let mut extra = 0usize;
                for &(bucket, s_bytes) in &sig.chunks {
                    let d_bytes = dense[bucket as usize];
                    if d_bytes != 0 {
                        extra += d_bytes.min(s_bytes) as usize;
                    }
                }
                work += sig.chunks.len();
                let common = scratch.acc[u] as usize + extra;
                let score = scaled(|| common, [sig.size, sz_d], minimum);
                if score >= minimum {
                    scratch.top_ge_min.push((u, score));
                }
            }
            for &(_, _, _, bucket, _) in &scratch.slices[split_idx..] {
                dense[bucket as usize] = 0;
            }
        }
    } else {
        for &u_u32 in &scratch.touched {
            let u = u_u32 as usize;
            let sig = &ctx.unique_sigs[u];
            if (min_size..=max_size).contains(&sig.size) {
                let common = scratch.acc[u] as usize;
                let score = scaled(|| common, [sig.size, sz_d], minimum);
                if score >= minimum {
                    scratch.top_ge_min.push((u, score));
                }
            }
        }
    }

    for &u_u32 in &scratch.touched {
        scratch.acc[u_u32 as usize] = 0;
    }
    scratch.touched.clear();

    if scratch.top_ge_min.is_empty() {
        return work;
    }

    scratch.expanded.clear();
    for &(u, score) in &scratch.top_ge_min {
        for &offer in &ctx.unique_to_offers[u] {
            let other_name = basename(&ctx.offered[offer].1.path) != dest_bn;
            scratch
                .expanded
                .push((std::cmp::Reverse(score), other_name, offer));
        }
    }
    scratch.expanded.sort_unstable();

    let top_len = scratch.expanded.len().min(SLOTS);
    // `candidate_slots` always retains the exact `top_len` offers in
    // `scratch.expanded[..top_len]` (largest `(score, same_name)`, breaking ties
    // by smallest `offer`). Slot order `[0..SLOTS]` can only affect tie-breaking
    // when two of those surviving winners share the exact same `(score, same_name)`.
    let needs_replay = ctx.offered.len() > SLOTS
        && scratch.expanded[..top_len]
            .windows(2)
            .any(|pair| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1));

    if needs_replay {
        // Replay `candidate_slots` ONLY up to the largest winning offer index,
        // reusing the already-computed `top_ge_min` scores and scoring `< minimum`
        // predecessors only when they appear before `max_winner_offer`.
        let max_winner_offer = scratch.expanded[..top_len]
            .iter()
            .map(|&(_, _, offer)| offer)
            .max()
            .unwrap_or(0);
        if scratch.unique_scores.len() < ctx.unique_sigs.len() {
            scratch.unique_scores.resize(ctx.unique_sigs.len(), 0);
        }
        for &(u, score) in &scratch.top_ge_min {
            scratch.unique_scores[u] = score;
        }
        let mut dense_ready = false;
        let mut cached_low: Vec<usize> = Vec::new();
        let mut slots: [Option<Slot>; SLOTS] = [None; SLOTS];
        let slot_key = |slot: &Option<Slot>| slot.map(|(score, same_name, _)| (score, same_name));
        for (offer, (_, source)) in ctx.offered.iter().enumerate().take(max_winner_offer + 1) {
            let score = match ctx.offer_to_unique[offer] {
                None => 0,
                Some(u) => {
                    let cached = scratch.unique_scores[u];
                    if cached != 0 {
                        cached
                    } else {
                        let sig = &ctx.unique_sigs[u];
                        if (min_size..=max_size).contains(&sig.size) {
                            if !dense_ready {
                                if scratch.dense.len() != BUCKETS {
                                    scratch.dense.resize(BUCKETS, 0);
                                }
                                for &(bucket, bytes) in &dest_sig.chunks {
                                    scratch.dense[bucket as usize] = bytes;
                                }
                                dense_ready = true;
                            }
                            let mut common = 0usize;
                            for &(bucket, s_bytes) in &sig.chunks {
                                let d_bytes = scratch.dense[bucket as usize];
                                if d_bytes != 0 {
                                    common += d_bytes.min(s_bytes) as usize;
                                }
                            }
                            work += sig.chunks.len() + 1;
                            let s = scaled(|| common, [sig.size, sz_d], minimum);
                            if s != 0 {
                                scratch.unique_scores[u] = s;
                                cached_low.push(u);
                            }
                            s
                        } else {
                            0
                        }
                    }
                }
            };
            let same_name = basename(&source.path) == dest_bn;
            let mut worst = 0;
            for index in 1..SLOTS {
                if slot_key(&slots[index]) < slot_key(&slots[worst]) {
                    worst = index;
                }
            }
            if slot_key(&slots[worst]) < Some((score, same_name)) {
                slots[worst] = Some((score, same_name, offer));
            }
        }
        if dense_ready {
            for &(bucket, _) in &dest_sig.chunks {
                scratch.dense[bucket as usize] = 0;
            }
        }
        for &(u, _) in &scratch.top_ge_min {
            scratch.unique_scores[u] = 0;
        }
        for u in cached_low {
            scratch.unique_scores[u] = 0;
        }
        let mut rank = 0usize;
        for slot in slots.into_iter().flatten() {
            let (score, same_name, offer) = slot;
            if score >= minimum
                && let Some(pairable_src) = ctx.offered[offer].0
            {
                let percent = (score / (MAX_SCORE / 100)) as u8;
                out.push((
                    std::cmp::Reverse(score),
                    !same_name,
                    [destination, rank],
                    (pairable_src, destination, percent),
                ));
                rank += 1;
            }
        }
        return work;
    }

    let mut rank = 0usize;
    for &(score, other_name, offer) in scratch.expanded.iter().take(SLOTS) {
        if let Some(pairable_src) = ctx.offered[offer].0 {
            let percent = (score.0 / (MAX_SCORE / 100)) as u8;
            out.push((
                score,
                other_name,
                [destination, rank],
                (pairable_src, destination, percent),
            ));
            rank += 1;
        }
    }
    work
}

fn detect_with_work(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    limit: &mut Limit,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<(BTreeMap<Vec<u8>, Rename>, usize), Error> {
    let mut loader = BlobLoader::Sequential {
        read: read_blob,
        scratch: SpanScratch::default(),
    };
    detect_core(removed, added, threshold, mode, limit, &mut loader)
}

fn detect_core<F: FnMut(&IndexEntry) -> Result<Vec<u8>, Error>>(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    limit: &mut Limit,
    loader: &mut BlobLoader<'_, F>,
) -> Result<(BTreeMap<Vec<u8>, Rename>, usize), Error> {
    let reusable = matches!(mode, Mode::Copies);
    let plain = matches!(mode, Mode::Plain | Mode::Merge(_));
    let slotted = !plain;
    let reused = match mode {
        Mode::Copies => Some(removed),
        Mode::WithCopies(all) | Mode::Harder(all, _) => Some(all),
        _ => None,
    };
    let (mut used, mut paired) = pair_exact(removed, added, reused);
    if let Mode::Merge(relevant) = mode {
        used.extend((0..removed.len()).filter(|&source| !relevant(removed[source])));
    }
    let mut work = 0;
    if threshold == 100
        || paired.len() == added.len()
        || (used.len() == removed.len() && !matches!(mode, Mode::WithCopies(_) | Mode::Harder(..)))
    {
        return Ok((paired, work));
    }
    // A name that is unique on both sides needs only half of the remaining
    // similarity to pair, even when another file is closer.
    if plain || matches!(mode, Mode::Renames) {
        let mut old = BTreeMap::new();
        let mut new = BTreeMap::new();
        for (index, entry) in removed.iter().enumerate() {
            if !used.contains(&index) {
                old.entry(basename(&entry.path))
                    .and_modify(|only| *only = None)
                    .or_insert(Some(index));
            }
        }
        for entry in added {
            if !paired.contains_key(&entry.path) {
                new.entry(basename(&entry.path))
                    .and_modify(|only| *only = None)
                    .or_insert(Some(*entry));
            }
        }
        let mut basename_pairs = Vec::new();
        for (name, dest) in new {
            let (Some(Some(index)), Some(dest)) = (old.get(name).copied(), dest) else {
                continue;
            };
            let source = removed[index];
            if file_type(source) != 0o100000 || file_type(dest) != 0o100000 {
                continue;
            }
            basename_pairs.push((index, source, dest));
        }
        if loader.is_odb() && !basename_pairs.is_empty() {
            let mut batch = Vec::with_capacity(basename_pairs.len() * 2);
            for &(_, source, dest) in &basename_pairs {
                batch.push(source);
                batch.push(dest);
            }
            loader.prefetch_odb(&batch)?;
        }
        let minimum = (u32::from(threshold) + 100) * (MAX_SCORE / 200);
        for (index, source, dest) in basename_pairs {
            let a = loader.load_one(source)?;
            let b = loader.load_one(dest)?;
            work += a.chunks.len() + b.chunks.len();
            if a.score(&b, minimum) >= minimum {
                used.insert(index);
                paired.insert(
                    dest.path.clone(),
                    Rename {
                        from: source.path.clone(),
                        score: a.similarity(&b),
                    },
                );
            }
        }
    }
    // Copy sources remain available even when already paired. Check the
    // entire offer here so the copy pass cannot restart a skipped search.
    let sources_left = match mode {
        Mode::WithCopies(all) => all.len(),
        Mode::Harder(all, modified) => {
            limit.modified_sources = Some(modified.len());
            all.len()
        }
        _ => removed.len() - used.len(),
    };
    if limit.exceeded(sources_left, added.len() - paired.len())
        || used.len() == removed.len()
        || paired.len() == added.len()
    {
        return Ok((paired, work));
    }

    if !slotted {
        let mut sources = BTreeMap::new();
        let mut first = BTreeMap::<u32, Vec<usize>>::new();
        for (index, entry) in removed.iter().enumerate() {
            if used.contains(&index) || file_type(entry) != 0o100000 {
                continue;
            }
            let signature = loader.load_one(entry)?;
            work += signature.chunks.len();
            for &seed in signature.seeds() {
                let early = first.entry(seed).or_default();
                if early.len() < POSTINGS {
                    early.push(index);
                }
            }
            sources.insert(index, signature);
        }
        let mut matches = Vec::new();
        for (destination, entry) in added.iter().enumerate() {
            if paired.contains_key(&entry.path)
                || file_type(entry) != 0o100000
                || sources.is_empty()
            {
                continue;
            }
            let signature = loader.load_one(entry)?;
            work += signature.chunks.len();
            let mut votes: BTreeMap<usize, u8> = BTreeMap::new();
            if sources.len() <= CANDIDATES {
                votes.extend(sources.keys().map(|&source| (source, 0)));
            } else {
                for &seed in signature.seeds() {
                    for &source in first.get(&seed).into_iter().flatten().take(POSTINGS) {
                        work += 1;
                        *votes.entry(source).or_default() += 1;
                    }
                }
            }
            let mut shortlist: Vec<_> = votes.into_iter().collect();
            shortlist.sort_unstable_by_key(|&(source, votes)| {
                (
                    std::cmp::Reverse(votes),
                    basename(&removed[source].path) != basename(&entry.path),
                    source,
                )
            });
            let other_name =
                |source: usize| basename(&removed[source].path) != basename(&entry.path);
            for (source, _) in shortlist.into_iter().take(CANDIDATES) {
                let old = &sources[&source];
                work += old.chunks.len().min(signature.chunks.len());
                let score = old.similarity(&signature);
                if score >= threshold {
                    matches.push((
                        std::cmp::Reverse(u32::from(score)),
                        other_name(source),
                        [source, destination],
                        (source, destination, score),
                    ));
                }
            }
        }
        matches.sort_unstable();
        for (_, _, _, (source, destination, score)) in matches {
            let entry = added[destination];
            if !paired.contains_key(&entry.path) && used.insert(source) {
                paired.insert(
                    entry.path.clone(),
                    Rename {
                        from: removed[source].path.clone(),
                        score,
                    },
                );
            }
        }
        return Ok((paired, work));
    }

    // Git offers a destination every source still in play, whatever its
    // type or size. An exact rename takes its source out of play only when
    // no copies are wanted. Each offer names its pairable source, if any.
    let mode = match mode {
        Mode::Harder(all, modified) => Mode::WithCopies(if limit.warning.modified_only {
            modified
        } else {
            all
        }),
        other => other,
    };
    let offered: Vec<(Option<usize>, &IndexEntry)> = match mode {
        Mode::Rewrites(all) | Mode::WithCopies(all) => {
            let pairable: BTreeMap<_, _> = (0..removed.len())
                .filter(|index| !used.contains(index))
                .map(|index| (removed[index].path.as_slice(), index))
                .collect();
            all.iter()
                .map(|entry| (pairable.get(entry.path.as_slice()).copied(), *entry))
                .collect()
        }
        _ => (0..removed.len())
            .filter(|index| !used.contains(index))
            .map(|index| (Some(index), removed[index]))
            .collect(),
    };
    let pending_dests: Vec<(usize, &IndexEntry)> = added
        .iter()
        .enumerate()
        .filter(|(_, entry)| !paired.contains_key(&entry.path) && file_type(entry) == 0o100000)
        .map(|(destination, entry)| (destination, *entry))
        .collect();
    if pending_dests.is_empty()
        || !offered
            .iter()
            .any(|(pairable, entry)| pairable.is_some() && file_type(entry) == 0o100000)
    {
        return Ok((paired, work));
    }

    if loader.is_odb() {
        let mut batch = Vec::with_capacity(offered.len() + pending_dests.len());
        for &(_, entry) in &offered {
            if file_type(entry) == 0o100000 {
                batch.push(entry);
            }
        }
        for &(_, entry) in &pending_dests {
            batch.push(entry);
        }
        loader.prefetch_odb(&batch)?;
    }

    let dedup_by_oid = loader.is_odb();
    let mut oid_to_unique: HashMap<ObjectId, usize> = HashMap::new();
    let mut unique_sigs: Vec<Signature> = Vec::new();
    let mut unique_to_offers: Vec<Vec<usize>> = Vec::new();
    let mut offer_to_unique: Vec<Option<usize>> = vec![None; offered.len()];
    for (offer, &(_, entry)) in offered.iter().enumerate() {
        if file_type(entry) != 0o100000 {
            continue;
        }
        if dedup_by_oid
            && !entry.id.is_null()
            && let Some(&u) = oid_to_unique.get(&entry.id)
        {
            offer_to_unique[offer] = Some(u);
            unique_to_offers[u].push(offer);
            continue;
        }
        let sig = loader.load_one(entry)?;
        work += sig.chunks.len();
        let u = unique_sigs.len();
        unique_sigs.push(sig);
        unique_to_offers.push(vec![offer]);
        offer_to_unique[offer] = Some(u);
        if dedup_by_oid && !entry.id.is_null() {
            oid_to_unique.insert(entry.id, u);
        }
    }

    let mut dest_sigs: Vec<Signature> = Vec::with_capacity(pending_dests.len());
    for &(_, entry) in &pending_dests {
        let sig = loader.load_one(entry)?;
        work += sig.chunks.len();
        dest_sigs.push(sig);
    }

    let index = SourceIndex::build(&unique_sigs);
    let minimum = u32::from(threshold) * (MAX_SCORE / 100);
    let ctx = SlottedContext {
        index: &index,
        unique_sigs: &unique_sigs,
        unique_to_offers: &unique_to_offers,
        offer_to_unique: &offer_to_unique,
        offered: &offered,
        minimum,
    };

    let mut matches: Vec<MatchRow> = Vec::new();
    #[cfg(unix)]
    let ran_parallel = if pending_dests.len() >= 32 && unique_sigs.len() >= 32 {
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(8))
            .min((pending_dests.len() / 16).max(1));
        if lanes > 1 {
            let chunk_size = (pending_dests.len() / (lanes * 4)).clamp(8, 64);
            let num_chunks = pending_dests.len().div_ceil(chunk_size);
            let next_chunk = std::sync::atomic::AtomicUsize::new(0);
            let active_lanes = lanes.min(num_chunks);
            let lane_out: Vec<std::sync::Mutex<(Vec<MatchRow>, usize)>> = (0..active_lanes)
                .map(|_| std::sync::Mutex::new((Vec::new(), 0)))
                .collect();
            let run_lane = |lane: usize| {
                let mut scratch = MatchScratch::new(unique_sigs.len());
                let mut local_matches = Vec::new();
                let mut local_work = 0usize;
                loop {
                    let c = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let start = c * chunk_size;
                    if start >= pending_dests.len() {
                        break;
                    }
                    let end = (start + chunk_size).min(pending_dests.len());
                    for i in start..end {
                        let (destination, entry) = pending_dests[i];
                        local_work += score_slotted_destination(
                            &ctx,
                            destination,
                            entry,
                            &dest_sigs[i],
                            &mut scratch,
                            &mut local_matches,
                        );
                    }
                }
                *lane_out[lane]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    (local_matches, local_work);
            };
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(active_lanes - 1);
                for lane in 1..active_lanes {
                    let run_lane = &run_lane;
                    if let Ok(h) =
                        std::thread::Builder::new().spawn_scoped(scope, move || run_lane(lane))
                    {
                        handles.push(h);
                    }
                }
                run_lane(0);
                for h in handles {
                    let _ = h.join();
                }
            });
            for slot in lane_out {
                let (local_matches, local_work) = slot
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                matches.extend(local_matches);
                work += local_work;
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    #[cfg(not(unix))]
    let ran_parallel = false;

    if !ran_parallel {
        let mut scratch = MatchScratch::new(unique_sigs.len());
        for (i, &(destination, entry)) in pending_dests.iter().enumerate() {
            work += score_slotted_destination(
                &ctx,
                destination,
                entry,
                &dest_sigs[i],
                &mut scratch,
                &mut matches,
            );
        }
    }

    matches.sort_unstable();
    for (_, _, _, (source, destination, score)) in matches {
        let entry = added[destination];
        if !paired.contains_key(&entry.path) && (reusable || used.insert(source)) {
            paired.insert(
                entry.path.clone(),
                Rename {
                    from: removed[source].path.clone(),
                    score,
                },
            );
        }
    }
    Ok((paired, work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::HashKind;

    #[test]
    fn large_diff_reads_only_unambiguous_basename_candidates() -> Result<(), Error> {
        for count in [1100, 11000] {
            let entries = |side: u8| -> Result<Vec<_>, Error> {
                let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(
                    HashKind::Sha1,
                    &[side; 20],
                )?);
                Ok((0..count)
                    .map(|i| IndexEntry {
                        path: if i == 0 {
                            format!("{side}/one")
                        } else {
                            format!("{side}/{i}/duplicate")
                        }
                        .into_bytes(),
                        id,
                        mode: 0o100644,
                        stage: 0,
                        intent_to_add: false,
                        assume_unchanged: false,
                        skip_worktree: false,
                    })
                    .collect())
            };
            let old = entries(1)?;
            let new = entries(2)?;
            let mut reads = 0;
            let pairs = detect_diff(
                &old.iter().collect::<Vec<_>>(),
                &new.iter().collect::<Vec<_>>(),
                50,
                Mode::Renames,
                |entry| {
                    reads += 1;
                    Ok([
                        b"shared line long enough for a move\n".as_slice(),
                        &entry.path,
                    ]
                    .concat())
                },
            )?;
            assert_eq!(reads, 2);
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[&new[0].path].from, old[0].path);
        }
        Ok(())
    }

    #[test]
    fn shared_seeds_keep_candidate_and_comparison_work_bounded() -> Result<(), Error> {
        let mut previous = None;
        for count in [10, 100, 1_000] {
            let old = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[1; 20])?);
            let new = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[2; 20])?);
            let entry = |side: u8, id, index: usize| IndexEntry {
                path: format!("{side}/{index:04}").into_bytes(),
                id,
                mode: 0o100644,
                stage: 0,
                intent_to_add: false,
                assume_unchanged: false,
                skip_worktree: false,
            };
            let removed: Vec<_> = (0..count).map(|index| entry(1, old, index)).collect();
            let added: Vec<_> = (0..count).map(|index| entry(2, new, index)).collect();
            let (_, work) = detect_with_work(
                &removed.iter().collect::<Vec<_>>(),
                &added.iter().collect::<Vec<_>>(),
                50,
                Mode::Plain,
                &mut Limit::new(0),
                |entry| {
                    Ok([
                        b"content shared by every candidate\n".as_slice(),
                        &entry.path,
                    ]
                    .concat())
                },
            )?;
            eprintln!("{count} files on each side: {work} units of rename matching work");
            assert!(work <= count * 32, "{count} files: {work} comparisons");
            if let Some(previous) = previous {
                assert!(work <= previous * 10);
            }
            previous = Some(work);
        }
        Ok(())
    }

    /// The source Git pairs: the best slot, the first of equals.
    fn slot_winner(offers: &[(u32, bool)]) -> Option<usize> {
        let mut best: Option<Slot> = None;
        for slot in candidate_slots(offers.iter().copied())
            .into_iter()
            .flatten()
        {
            if best.is_none_or(|(score, name, _)| (score, name) < (slot.0, slot.1)) {
                best = Some(slot);
            }
        }
        best.map(|(_, _, offer)| offer)
    }

    #[test]
    fn candidate_slots_reproduce_probed_git_choices() {
        const X: u32 = 85;
        // Similarity percentages in path order and the offer C Git 2.56.0
        // paired with a destination 85% similar to each `X`.
        let rows: &[(&[u32], usize)] = &[
            (&[10, 20, X, 30, X], 4),
            (&[30, 20, X, 10, X], 2),
            (&[10, 10, X, 10, X], 4),
            (&[X, 10, 20, 30, X], 0),
            (&[10, 20, X, 30, 40, X], 5),
            (&[10, X, 20, 30, X], 4),
            (&[20, X, 10, 30, X], 1),
            (&[10, X, X, 20, X], 4),
            (&[10, 20, X, X], 2),
            (&[0, 0, X, 0, X], 4),
            (&[10, 20, 30, 40, X, 45, X], 4),
            (&[X, X, 10, 20, 30], 0),
            (&[10, 20, 30, X, X], 4),
            (&[10, 20, 30, 40, X, X], 4),
            (&[X, X, X, X, X], 0),
            (&[X, X, X, X, X, X, X, X, X], 0),
            (&[10, 10, X, 10, X, X], 4),
        ];
        for (scores, expected) in rows {
            let offers: Vec<_> = scores.iter().map(|score| (score * 600, false)).collect();
            assert_eq!(slot_winner(&offers), Some(*expected), "{scores:?}");
        }
        // A source sharing the destination's basename outranks its equals.
        let named: &[(&[(u32, bool)], usize)] = &[
            (&[(X, false), (X, true), (X, true)], 1),
            (
                &[(X, false), (X, false), (X, false), (X, true), (X, true)],
                4,
            ),
            (
                &[
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, true),
                    (X, true),
                ],
                5,
            ),
            (
                &[(10, true), (10, true), (X, false), (10, false), (X, false)],
                2,
            ),
        ];
        for (offers, expected) in named {
            assert_eq!(slot_winner(offers), Some(*expected), "{offers:?}");
        }
        assert_eq!(slot_winner(&[]), None);
    }

    #[test]
    fn size_gap_scores_zero_only_past_the_threshold() {
        let body = |lines: usize| -> Vec<u8> {
            (0..lines)
                .flat_map(|line| format!("shared line {line:04}\n").into_bytes())
                .collect()
        };
        let repeated = Signature::new(&vec![b'\n'; 1024 * 1024]);
        assert_eq!(repeated.chunks.len(), 1);
        assert!(repeated.chunks.capacity() <= 4);
        let small = Signature::new(&body(50));
        let double = Signature::new(&body(100));
        let more = Signature::new(&body(101));
        assert_eq!(small.score(&double, 30_000), 30_000);
        assert_eq!(small.score(&more, 30_000), 0);
        assert_eq!(more.score(&small, 30_000), 0);
        assert_eq!(small.score(&more, 29_400), 29_702);
        assert_eq!(small.score(&small, 60_000), 60_000);
        assert_eq!(Signature::new(b"").score(&Signature::new(b""), 0), 0);
    }

    fn tie_entries(scores: &[u32], extra: usize) -> Result<Vec<IndexEntry>, Error> {
        (0..scores.len() + extra)
            .map(|index| {
                // Equal scores name one blob, as identical files do.
                let score = scores.get(index).copied().unwrap_or(1000 + index as u32);
                let mut id = [0_u8; 20];
                id[..4].copy_from_slice(&score.to_be_bytes());
                Ok(IndexEntry {
                    path: format!("p{index:04}/f.c").into_bytes(),
                    id: ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &id)?),
                    mode: 0o100644,
                    stage: 0,
                    intent_to_add: false,
                    assume_unchanged: false,
                    skip_worktree: false,
                })
            })
            .collect()
    }

    fn tie_blob(entry: &IndexEntry) -> Vec<u8> {
        let id = entry.id.as_bytes();
        let shared = u32::from_be_bytes([id[0], id[1], id[2], id[3]]) as usize;
        (0..100)
            .flat_map(|line| {
                if line < shared && shared <= 100 {
                    format!("shared line {line:04}\n")
                } else {
                    format!("only in {shared} {line:04}\n")
                }
                .into_bytes()
            })
            .collect()
    }

    fn tie_source(mode: Mode<'_>, scores: &[u32], extra: usize) -> Result<Option<Vec<u8>>, Error> {
        let removed = tie_entries(scores, extra)?;
        let mut added = tie_entries(&[100], 0)?;
        added[0].path = b"z/to.c".to_vec();
        let (pairs, _) = detect_with_work(
            &removed.iter().collect::<Vec<_>>(),
            &added.iter().collect::<Vec<_>>(),
            50,
            mode,
            &mut Limit::new(0),
            |entry| Ok(tie_blob(entry)),
        )?;
        Ok(pairs
            .get(added[0].path.as_slice())
            .map(|pair| pair.from.clone()))
    }

    #[test]
    fn diff_ties_follow_slots_and_other_callers_keep_path_order() -> Result<(), Error> {
        let later = Some(b"p0004/f.c".to_vec());
        let first = Some(b"p0002/f.c".to_vec());
        for mode in [Mode::Renames, Mode::Copies] {
            assert_eq!(tie_source(mode, &[10, 20, 85, 30, 85], 0)?, later);
            assert_eq!(tie_source(mode, &[30, 20, 85, 10, 85], 0)?, first);
            assert_eq!(tie_source(mode, &[10, 20, 85, 85], 0)?, first);
        }
        assert_eq!(tie_source(Mode::Plain, &[10, 20, 85, 30, 85], 0)?, first);
        Ok(())
    }

    #[test]
    fn unpairable_copy_sources_hold_slots_in_the_rename_pass() -> Result<(), Error> {
        let all = tie_entries(&[10, 20, 85, 30, 85], 0)?;
        let all: Vec<_> = all.iter().collect();
        let removed = [all[2], all[4]];
        let mut added = tie_entries(&[100], 0)?;
        added[0].path = b"z/to.c".to_vec();
        let added = [&added[0]];
        let mut reads = 0;
        let mut source = |mode| -> Result<_, Error> {
            let pairs = detect_diff(&removed, &added, 50, mode, |entry| {
                reads += 1;
                Ok(tie_blob(entry))
            })?;
            Ok(pairs
                .get(b"z/to.c".as_slice())
                .map(|pair| pair.from.clone()))
        };
        assert_eq!(source(Mode::Renames)?, Some(b"p0002/f.c".to_vec()));
        for mode in [Mode::WithCopies(&all), Mode::Rewrites(&all)] {
            assert_eq!(source(mode)?, Some(b"p0004/f.c".to_vec()));
        }
        // Three blobs for plain renames, then those and the other three.
        assert_eq!(reads, 15);
        Ok(())
    }

    #[test]
    fn closer_sources_that_cannot_pair_crowd_out_a_farther_one() -> Result<(), Error> {
        let all = tie_entries(&[90, 95, 85, 60, 80], 0)?;
        let all: Vec<_> = all.iter().collect();
        let mut added = tie_entries(&[100], 0)?;
        added[0].path = b"z/to.c".to_vec();
        let pair = |mode| {
            detect_diff(&[all[3]], &[&added[0]], 50, mode, |entry| {
                Ok(tie_blob(entry))
            })
        };
        assert_eq!(pair(Mode::Renames)?.len(), 1);
        assert_eq!(pair(Mode::Rewrites(&all[1..]))?.len(), 1);
        assert_eq!(pair(Mode::Rewrites(&all))?.len(), 0);
        assert_eq!(pair(Mode::WithCopies(&all))?.len(), 0);
        Ok(())
    }

    #[test]
    fn exact_pairs_follow_destination_order_and_copies_reuse_sources() -> Result<(), Error> {
        let entry = |path: &str| -> Result<_, Error> {
            let mut entry = tie_entries(&[100], 0)?.remove(0);
            entry.path = path.as_bytes().to_vec();
            Ok(entry)
        };
        let from = |pairs: &BTreeMap<Vec<u8>, Rename>, path: &str| {
            pairs
                .get(path.as_bytes())
                .map(|pair| String::from_utf8_lossy(&pair.from).into_owned())
        };
        let (kept, gone) = (entry("k/b")?, entry("m/c")?);
        let added = [entry("n/a")?, entry("n/b")?, entry("n/c")?];
        let added: Vec<_> = added.iter().collect();
        let (used, pairs) = pair_exact(&[&gone], &added, None);
        assert_eq!((used.len(), pairs.len()), (1, 1));
        // The first destination takes it, whoever shares its basename.
        assert_eq!(from(&pairs, "n/a").as_deref(), Some("m/c"));
        let (used, pairs) = pair_exact(&[&gone], &added, Some(&[&kept, &gone]));
        assert_eq!(used.len(), 1);
        for (to, source) in [("n/a", "m/c"), ("n/b", "k/b"), ("n/c", "m/c")] {
            assert_eq!(from(&pairs, to).as_deref(), Some(source), "{to}");
        }
        Ok(())
    }

    #[test]
    fn similarity_ignores_the_carriage_return_of_crlf_text_only() {
        let lf = b"alpha\nbeta\ngamma\n".repeat(20);
        let crlf = String::from_utf8_lossy(&lf)
            .replace('\n', "\r\n")
            .into_bytes();
        // Nothing was lost or added, whichever side has the CRs. The CRs of
        // the old side still count as removed, as in Git.
        assert_eq!(changed_bytes(&lf, &crlf), 0);
        assert_eq!(changed_bytes(&crlf, &lf), 60);
        let binary = |text: &[u8]| [b"\0", text].concat();
        assert_eq!(
            changed_bytes(&binary(&lf), &binary(&crlf)),
            binary(&lf).len() + binary(&crlf).len()
        );
        for length in [62, 63, 64, 65] {
            let line = |end: &[u8]| [&vec![b'z'; length][..], end, b"tail\n"].concat();
            assert_eq!(changed_bytes(&line(b"\n"), &line(b"\r\n")), 0, "{length}");
        }
    }

    #[test]
    fn slot_replay_preserves_git_order_past_1024_sources() -> Result<(), Error> {
        let scores = [10, 20, 85, 30, 85];
        for extra in [1019, 1020, 2048] {
            assert_eq!(
                tie_source(Mode::Renames, &scores, extra)?,
                Some(b"p0004/f.c".to_vec()),
                "extra={extra}"
            );
        }
        Ok(())
    }
}
