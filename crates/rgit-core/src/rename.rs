//! Pair additions and deletions with deterministic, bounded content matching.
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::{Error, IndexEntry, ObjectId};

const SEEDS: usize = 32;
const POSTINGS: usize = 8;
const CANDIDATES: usize = 16;
/// Git's similarity scale. The printed percentage is `score / 600`.
const MAX_SCORE: u32 = 60_000;
/// Git keeps this many candidate sources for each destination.
const SLOTS: usize = 4;
/// Candidate slots are not replayed over more sources than this, or once one
/// detection has spent this many chunk lookups replaying them. Past either
/// cap, equal candidates keep path order.
const SLOT_SOURCES: usize = 1024;
const SLOT_WORK: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub from: Vec<u8>,
    pub score: u8,
}

struct Signature {
    /// Sorted unique `(bucket, total_bytes)` pairs for cache-local two-pointer intersection.
    chunks: Vec<(u64, usize)>,
    size: usize,
    /// Bytes in `chunks`, which leave out the CR of a CRLF in text.
    counted: usize,
}

/// Split content into spans, a line or 64 bytes of a longer one, and pass on
/// each span's fingerprint and length.
fn spans(mut bytes: &[u8], mut each: impl FnMut(u64, usize)) {
    const SPAN: usize = 64;
    let text = !crate::diff_options::is_binary(bytes, b"");
    while !bytes.is_empty() {
        // Git compares text lines without the CR before their LF, which
        // does not count toward the length of the span.
        let newline = bytes[..bytes.len().min(SPAN + 1)]
            .iter()
            .position(|&byte| byte == b'\n');
        let line = newline.map(|end| {
            let cr = text && bytes[..end].ends_with(b"\r");
            (end + 1, end - usize::from(cr))
        });
        let (used, kept, ending) = match line {
            Some((used, kept)) if kept < SPAN => (used, kept, &b"\n"[..]),
            _ => {
                let span = bytes.len().min(SPAN);
                (span, span, &b""[..])
            }
        };
        // Git counts bytes by span bucket, including collisions. Rotate
        // across both words, but don't carry a byte addition into the
        // high word. The final mix also wraps at 32 bits (PWR-1087).
        let fingerprint = bytes[..kept]
            .iter()
            .chain(ending)
            .fold(0_u64, |state, &byte| {
                let rotated = state.rotate_left(7);
                let low = (rotated as u32).wrapping_add(u32::from(byte));
                (rotated & 0xffff_ffff_0000_0000) | u64::from(low)
            });
        let high = (fingerprint >> 32) as u32;
        let bucket = (fingerprint as u32).wrapping_add(high.wrapping_mul(97)) % 107_927;
        each(u64::from(bucket), kept + ending.len());
        bytes = &bytes[used..];
    }
}

/// Similarity on Git's scale of files that share `common` bytes. A pair
/// whose sizes alone rule out `minimum` scores zero, which ranks it below
/// any pair sharing content.
fn scaled(common: impl FnOnce() -> usize, sizes: [usize; 2], minimum: u32) -> u32 {
    let larger = sizes[0].max(sizes[1]) as u128;
    let gap = sizes[0].abs_diff(sizes[1]) as u128;
    let scale = u128::from(MAX_SCORE);
    if larger == 0 || gap * scale > larger * u128::from(MAX_SCORE.saturating_sub(minimum)) {
        return 0;
    }
    (common() as u128 * scale / larger) as u32
}

impl Signature {
    fn new(bytes: &[u8]) -> Self {
        let mut buckets = std::collections::BTreeMap::new();
        let mut counted = 0;
        spans(bytes, |key, length| {
            *buckets.entry(key).or_insert(0usize) += length;
            counted += length;
        });
        let chunks = buckets.into_iter().collect();
        Self {
            chunks,
            size: bytes.len(),
            counted,
        }
    }

    fn seeds(&self) -> impl Iterator<Item = &u64> {
        self.chunks.iter().take(SEEDS).map(|(key, _)| key)
    }

    fn common_bytes(&self, other: &Self) -> usize {
        let (a, b) = (self.chunks.as_slice(), other.chunks.as_slice());
        let (mut i, mut j, mut common) = (0, 0, 0);
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    common += a[i].1.min(b[j].1);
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
    chunks: HashMap<u64, (usize, usize, usize)>,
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

fn detect_with_work(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode<'_>,
    limit: &mut Limit,
    mut read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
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
        let minimum = (u32::from(threshold) + 100) * (MAX_SCORE / 200);
        for (name, dest) in new {
            let (Some(Some(index)), Some(dest)) = (old.get(name).copied(), dest) else {
                continue;
            };
            let source = removed[index];
            if file_type(source) != 0o100000 || file_type(dest) != 0o100000 {
                continue;
            }
            let a = Signature::new(&read_blob(source)?);
            let b = Signature::new(&read_blob(dest)?);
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
    let mut sources = BTreeMap::new();
    let mut first = BTreeMap::<u64, Vec<usize>>::new();
    let mut inverted = BTreeMap::<(u64, usize), Vec<usize>>::new();
    for (index, entry) in removed.iter().enumerate() {
        if used.contains(&index) || file_type(entry) != 0o100000 {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        for &seed in signature.seeds() {
            // In a large diff a common header can fill the posting list
            // with files too large to match a small destination. Index
            // by size too, so the lookup cap applies to eligible sources.
            let early = first.entry(seed).or_default();
            if early.len() < POSTINGS {
                early.push(index);
                continue;
            }
            if !slotted {
                continue;
            }
            let posting = inverted.entry((seed, signature.size)).or_default();
            if posting.len() < POSTINGS {
                posting.push(index);
            }
        }
        sources.insert(index, signature);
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
    let mut twins: BTreeMap<ObjectId, usize> = BTreeMap::new();
    for (_, source) in &offered {
        if file_type(source) == 0o100000 {
            *twins.entry(source.id).or_default() += 1;
        }
    }
    let crowded = offered.iter().any(|(pairable, _)| pairable.is_none());
    let mut unpairable: BTreeMap<usize, Signature> = BTreeMap::new();
    let replay = slotted && offered.len() > SLOTS && offered.len() <= SLOT_SOURCES;
    let minimum = u32::from(threshold) * (MAX_SCORE / 100);
    let mut slot_work = SLOT_WORK;
    let mut matches = Vec::new();
    for (destination, entry) in added.iter().enumerate() {
        if paired.contains_key(&entry.path) || file_type(entry) != 0o100000 || sources.is_empty() {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        // Compare every source when there are few, as Git does. Seeds pick
        // the likely ones among many.
        let mut votes: BTreeMap<usize, u8> = BTreeMap::new();
        if sources.len() <= CANDIDATES {
            votes.extend(sources.keys().map(|&source| (source, 0)));
        } else {
            let (min, max) = if slotted && threshold != 0 {
                let size = signature.size as u128;
                let percent = u128::from(threshold.min(100));
                (
                    (size * percent).div_ceil(100) as usize,
                    usize::try_from(size * 100 / percent).unwrap_or(usize::MAX),
                )
            } else {
                (0, usize::MAX)
            };
            for &seed in signature.seeds() {
                // Keep the original path-order votes when eligible. Fill
                // vacant slots from nearby sizes, bounding both directions
                // so a common header never requires a full source scan.
                let early = first
                    .get(&seed)
                    .into_iter()
                    .flatten()
                    .filter(|&i| (min..=max).contains(&sources[i].size));
                let smaller = inverted
                    .range((seed, min)..(seed, signature.size))
                    .rev()
                    .flat_map(|(_, posting)| posting);
                let larger = inverted
                    .range((seed, signature.size)..=(seed, max))
                    .flat_map(|(_, posting)| posting);
                let mut smaller = smaller.peekable();
                let mut larger = larger.peekable();
                let nearby = std::iter::from_fn(|| {
                    let rank = |i: &&usize| (sources[*i].size.abs_diff(signature.size), **i);
                    match (smaller.peek(), larger.peek()) {
                        (Some(a), Some(b)) if rank(a) < rank(b) => smaller.next(),
                        (_, Some(_)) => larger.next(),
                        _ => smaller.next(),
                    }
                });
                for &source in early.chain(nearby).take(POSTINGS) {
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
        let other_name = |source: usize| basename(&removed[source].path) != basename(&entry.path);
        if !slotted {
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
            continue;
        }
        let mut ranked = Vec::new();
        for (source, _) in shortlist.into_iter().take(CANDIDATES) {
            let old = &sources[&source];
            work += old.chunks.len().min(signature.chunks.len());
            let score = old.score(&signature, minimum);
            if score >= minimum {
                ranked.push((std::cmp::Reverse(score), other_name(source), source));
            }
        }
        ranked.sort_unstable();
        // Distinct candidates fill the slots best first, so only equal ones
        // need the replay: two shortlisted sources that rank alike, or one
        // whose blob another offered source shares. A source that cannot
        // pair can also take a slot from one that could.
        let tied = ranked
            .windows(2)
            .any(|pair| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1))
            || ranked
                .iter()
                .any(|&(_, _, source)| twins.get(&removed[source].id).is_some_and(|&n| n > 1));
        if replay && (tied || crowded) && slot_work > 0 {
            // Once one replay does not fit, later destinations skip theirs
            // too, so the outcome never depends on what remains.
            let budget = slot_work;
            let mut offers = Vec::with_capacity(offered.len());
            for (offer, (pairable, source)) in offered.iter().enumerate() {
                let old = match pairable {
                    Some(index) => sources.get(index),
                    None if file_type(source) == 0o100000 => {
                        let read = match unpairable.entry(offer) {
                            Entry::Occupied(read) => read.into_mut(),
                            Entry::Vacant(unread) => {
                                let signature = Signature::new(&read_blob(source)?);
                                slot_work = slot_work.saturating_sub(signature.chunks.len() + 1);
                                unread.insert(signature)
                            }
                        };
                        Some(&*read)
                    }
                    None => None,
                };
                let score = old.map_or(0, |old| {
                    let lookups = old.chunks.len().min(signature.chunks.len()) + 1;
                    slot_work = slot_work.saturating_sub(lookups);
                    old.score(&signature, minimum)
                });
                if slot_work == 0 {
                    break;
                }
                offers.push((score, basename(&source.path) == basename(&entry.path)));
            }
            work += budget - slot_work;
            if slot_work > 0 {
                ranked = candidate_slots(offers)
                    .iter()
                    .flatten()
                    .filter(|&&(score, _, _)| score >= minimum)
                    .filter_map(|&(score, same_name, offer)| {
                        Some((std::cmp::Reverse(score), !same_name, offered[offer].0?))
                    })
                    .collect();
            }
        }
        // Git orders equal scores by destination and then by slot.
        for (rank, (score, other_name, source)) in ranked.into_iter().take(SLOTS).enumerate() {
            let percent = (score.0 / (MAX_SCORE / 100)) as u8;
            matches.push((
                score,
                other_name,
                [destination, rank],
                (source, destination, percent),
            ));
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
    fn slot_replay_stops_at_the_source_cap() -> Result<(), Error> {
        let scores = [10, 20, 85, 30, 85];
        let fits = SLOT_SOURCES - scores.len();
        assert_eq!(
            tie_source(Mode::Renames, &scores, fits)?,
            Some(b"p0004/f.c".to_vec())
        );
        assert_eq!(
            tie_source(Mode::Renames, &scores, fits + 1)?,
            Some(b"p0002/f.c".to_vec())
        );
        Ok(())
    }
}
