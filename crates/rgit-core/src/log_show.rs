//! Commit history and object display data. Formatting metadata is a CLI concern.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    BStr, Error, GraphLimits, IndexEntry, ObjectId, ObjectKind, Repository,
    diff::{Version, render_patch},
    diff_options::{ContentDiff, DiffFilter},
    fsx::Anchor,
    graph::commit_parents,
    history_filter::FilterOptions,
    inspection::{InspectionObjects, decode_tree, object_link, store_corrupt},
    rev_list::RevListOptions,
    store::HashKind,
};

pub struct Commit<'a> {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Person<'a>,
    pub committer: Person<'a>,
    pub encoding: Option<&'a [u8]>,
    pub message: &'a [u8],
}

pub struct Person<'a> {
    pub raw: &'a [u8],
    pub name: &'a [u8],
    pub email: &'a [u8],
    pub seconds: i64,
    pub zone: &'a str,
}

/// Object validation checks the spelling, not the range of hours or minutes.
pub(crate) fn valid_timezone(zone: &[u8]) -> bool {
    zone.len() == 5 && matches!(zone[0], b'+' | b'-') && zone[1..].iter().all(u8::is_ascii_digit)
}

#[derive(Clone, Copy)]
pub(crate) enum DateProblem {
    Date,
    Zone,
}

// Validate the stored bytes, independently of the recovery used for
// display and traversal. Extra spaces before the timestamp are allowed.
pub(crate) fn date_problem(identity: &[u8]) -> Option<DateProblem> {
    let close = identity.iter().position(|&b| b == b'>')?;
    let Some(date) = identity[close + 1..].strip_prefix(b" ") else {
        return Some(DateProblem::Date);
    };
    let date = date.trim_ascii_start();
    let digits = date.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return Some(DateProblem::Date);
    }
    match date[digits..].strip_prefix(b" ") {
        None => Some(DateProblem::Date),
        Some(zone) if valid_timezone(zone) => None,
        Some(_) => Some(DateProblem::Zone),
    }
}

fn split_date(date: &[u8]) -> (&[u8], &[u8]) {
    let date = date.trim_ascii();
    let split = date
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(date.len());
    date.split_at(split)
}

/// Git reads the initial signed decimal digits even in an old, malformed zone.
fn numeric_zone(suffix: &[u8]) -> Option<&str> {
    let zone = suffix.trim_ascii_start();
    let [b'+' | b'-', b'0'..=b'9', rest @ ..] = zone else {
        return None;
    };
    let len = 2 + rest.iter().take_while(|b| b.is_ascii_digit()).count();
    std::str::from_utf8(&zone[..len]).ok()
}

impl<'a> Person<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self, Error> {
        Self::parse_identity(raw, false)
    }

    /// The displayed date can be absent even when the commit's Unix timestamp
    /// is usable for ordering. Recover short zones from the unmodified header.
    pub fn display_zone(&self) -> Option<&str> {
        if let Some(close) = self.raw.iter().position(|&b| b == b'>') {
            let (seconds, suffix) = split_date(&self.raw[close + 1..]);
            if !seconds.iter().all(u8::is_ascii_digit) {
                return None;
            }
            numeric_zone(suffix)
        } else {
            // Synthetic identities have no original header.
            Some(self.zone)
        }
    }

    fn parse_identity(raw: &'a [u8], commit: bool) -> Result<Self, Error> {
        let malformed = || store_corrupt("Malformed object identity");
        let open = raw
            .iter()
            .position(|&byte| byte == b'<')
            .ok_or_else(malformed)?;
        let close = raw
            .iter()
            .position(|&byte| byte == b'>')
            .filter(|close| *close > open)
            .ok_or_else(malformed)?;
        let (seconds, suffix) = split_date(&raw[close + 1..]);
        let zone = if let Some(zone) = suffix
            .strip_prefix(b" ")
            .filter(|zone| valid_timezone(zone))
        {
            std::str::from_utf8(zone).map_err(|_| malformed())?
        } else if commit {
            // Existing signature consumers index four digits. Keep a safe
            // fallback here and use the raw header for date presentation.
            numeric_zone(suffix)
                .filter(|zone| zone.len() >= 5 && zone.parse::<i32>().is_ok())
                .unwrap_or("+0000")
        } else {
            return Err(malformed());
        };
        Ok(Self {
            raw,
            name: raw[..open].trim_ascii_end(),
            email: &raw[open + 1..close],
            seconds: std::str::from_utf8(seconds)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(malformed)?,
            zone,
        })
    }
}

impl<'a> Commit<'a> {
    pub fn parse(data: &'a [u8], hash: HashKind) -> Result<Self, Error> {
        let tree = object_link(data, b"tree ", hash)?;
        let parents = commit_parents(data, hash)?;
        let mut lines = data.split(|&byte| byte == b'\n').skip(1 + parents.len());
        let mut person = |prefix: &[u8]| {
            Person::parse_identity(
                lines
                    .next()
                    .and_then(|line| line.strip_prefix(prefix))
                    .ok_or_else(|| store_corrupt("Missing commit identity"))?,
                true,
            )
        };
        let author = person(b"author ")?;
        let committer = person(b"committer ")?;
        let (headers, message) = split_message(data)?;
        let encoding = headers
            .split(|b| *b == b'\n')
            .find_map(|line| line.strip_prefix(b"encoding "));
        Ok(Self {
            tree,
            parents,
            author,
            committer,
            encoding,
            message,
        })
    }
}

/// Git commit encoding headers describe the input bytes. Keep the original
/// buffer for signatures and fall back to it when conversion is not lossless.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Latin1,
    None,
}

impl Encoding {
    pub fn parse(name: &[u8]) -> Result<Self, Error> {
        match name.to_ascii_lowercase().as_slice() {
            b"utf-8" | b"utf8" => Ok(Self::Utf8),
            b"iso-8859-1" | b"iso8859-1" | b"latin1" | b"latin-1" => Ok(Self::Latin1),
            b"none" => Ok(Self::None),
            _ => Err(Error::UnsupportedCapability("log encoding")),
        }
    }

    pub fn convert<'a>(self, input: Option<&[u8]>, bytes: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        use std::borrow::Cow;
        let source = Self::parse(input.unwrap_or(b"UTF-8"));
        match (source, self) {
            (Ok(Self::Latin1), Self::Utf8) => Cow::Owned(
                bytes
                    .iter()
                    .copied()
                    .map(char::from)
                    .collect::<String>()
                    .into_bytes(),
            ),
            (Ok(Self::Utf8), Self::Latin1) => std::str::from_utf8(bytes)
                .ok()
                .and_then(|text| {
                    text.chars()
                        .map(|ch| u8::try_from(ch).ok())
                        .collect::<Option<Vec<_>>>()
                })
                .map_or(Cow::Borrowed(bytes), Cow::Owned),
            _ => Cow::Borrowed(bytes),
        }
    }
}

/// A message line without trailing whitespace. Git's whitespace has neither
/// form feeds nor vertical tabs, so a line holding only those is not blank.
pub fn trim_line(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .rposition(|&byte| !crate::diff_options::is_space(byte))
        .map_or(0, |last| last + 1);
    &line[..end]
}

/// The lines of a message's first paragraph, trimmed.
pub fn subject_lines(message: &[u8]) -> impl Iterator<Item = &[u8]> {
    message
        .split(|&byte| byte == b'\n')
        .map(trim_line)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
}

pub fn commit_subject(message: &[u8]) -> Vec<u8> {
    subject_lines(message).collect::<Vec<_>>().join(&b' ')
}

pub fn split_message(data: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let end = data
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(|| store_corrupt("Missing object message separator"))?;
    Ok((&data[..end + 1], &data[end + 2..]))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HistoryDiff {
    None,
    StatPatch,
    Patch,
    Stat,
    NameOnly,
    NameStatus,
    Dirstat {
        mode: DirstatMode,
        stat: bool,
        patch: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirstatMode {
    Changes,
    Lines,
    Files,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Decorate {
    #[default]
    No,
    Short,
    Full,
}

/// Explicit inclusions override configuration exclusions. Command-line
/// exclusions still win. Match the full ref before shortening its label.
#[derive(Default)]
pub struct DecorationFilter {
    pub include: Vec<Vec<u8>>,
    pub exclude: Vec<Vec<u8>>,
    pub configured: Vec<Vec<u8>>,
}

impl DecorationFilter {
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty() && self.configured.is_empty()
    }

    fn selects(&self, name: &[u8], budget: &mut usize) -> Result<bool, Error> {
        let mut matches = |patterns: &[Vec<u8>]| -> Result<bool, Error> {
            for raw in patterns {
                let (mut pattern, target) = if raw == b"HEAD" || raw.starts_with(b"refs/") {
                    (raw.as_slice(), name)
                } else if let Some(short) = name.strip_prefix(b"refs/") {
                    (raw.as_slice(), short)
                } else {
                    continue;
                };
                while let Some(short) = pattern.strip_suffix(b"/") {
                    pattern = short;
                }
                *budget = budget
                    .checked_sub((pattern.len() + 1).saturating_mul(target.len() + 1))
                    .ok_or(Error::UnsupportedCapability(
                        "decoration pattern work limit",
                    ))?;
                if target == pattern
                    || target
                        .strip_prefix(pattern)
                        .is_some_and(|rest| rest.starts_with(b"/"))
                    || crate::store::glob::wild(pattern, target, false, false)
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if matches(&self.exclude)? {
            return Ok(false);
        }
        if self.include.is_empty() {
            Ok(!matches(&self.configured)?)
        } else {
            matches(&self.include)
        }
    }
}

impl Repository {
    /// Attach the requested subset of decorations to a completed history.
    pub fn decorate_filtered(
        &self,
        history: &mut [HistoryEntry],
        style: Decorate,
        filter: &DecorationFilter,
    ) -> Result<(), Error> {
        if style == Decorate::No || history.is_empty() {
            return Ok(());
        }
        let mut labels = self.filtered_decorations(style, filter)?;
        for entry in history {
            // Separate merge sections share a commit and its decorations.
            entry.decorations = if entry.diff.from_parent.is_some() {
                labels.get(&entry.id).cloned()
            } else {
                labels.remove(&entry.id)
            }
            .unwrap_or_default();
        }
        Ok(())
    }

    /// A reflog may visit a decorated commit more than once.
    pub fn decorate_reflog(
        &self,
        walk: &mut crate::reflog::ReflogWalk,
        style: Decorate,
        filter: &DecorationFilter,
    ) -> Result<(), Error> {
        if style == Decorate::No || walk.entries.is_empty() {
            return Ok(());
        }
        let labels = self.filtered_decorations(style, filter)?;
        for record in &mut walk.entries {
            record.entry.decorations = labels.get(&record.entry.id).cloned().unwrap_or_default();
        }
        Ok(())
    }

    fn filtered_decorations(
        &self,
        style: Decorate,
        filter: &DecorationFilter,
    ) -> Result<HashMap<ObjectId, Vec<Decoration>>, Error> {
        if filter.is_empty() {
            return self.history_decorations(style);
        }
        let mut budget = crate::store::glob::budget();
        let mut labels = HashMap::<ObjectId, Vec<Decoration>>::new();
        let shorten = |name: &[u8]| {
            if style == Decorate::Short {
                for prefix in [b"refs/heads/".as_slice(), b"refs/remotes/", b"refs/tags/"] {
                    if let Some(short) = name.strip_prefix(prefix) {
                        return short.to_vec();
                    }
                }
            }
            name.to_vec()
        };
        let (branch, head) = self.inner.head_reference()?;
        let show_head = filter.selects(b"HEAD", &mut budget)?;
        if show_head && let Some(head) = head {
            let label = if let Some(name) = branch.as_deref()
                && filter.selects(name, &mut budget)?
            {
                [b"HEAD -> ".as_slice(), &shorten(name)].concat()
            } else {
                b"HEAD".to_vec()
            };
            labels.entry(head.into()).or_default().push(Decoration {
                label,
                kind: DecorationKind::Head,
            });
        }
        let mut reader = crate::store::odb::ReadSession::new(self.inner.object_database()?);
        for reference in self.inner.query_refs(|_| true, true)?.into_iter().rev() {
            let name = reference.name.as_slice();
            if show_head && branch.as_deref() == Some(name) || !filter.selects(name, &mut budget)? {
                continue;
            }
            let (id, obj) = reader.peel(reference.oid, None)?;
            if obj.kind != ObjectKind::Commit.kernel() {
                continue;
            }
            let mut label = shorten(name);
            let kind = if name.starts_with(b"refs/tags/") {
                label = [b"tag: ".as_slice(), &label].concat();
                DecorationKind::Tag
            } else if name.starts_with(b"refs/remotes/") {
                DecorationKind::Remote
            } else if name == b"refs/stash" {
                DecorationKind::Stash
            } else {
                DecorationKind::Branch
            };
            labels
                .entry(id.into())
                .or_default()
                .push(Decoration { label, kind });
        }
        Ok(labels)
    }
}

pub struct HistoryOptions<'a> {
    pub walk: RevListOptions,
    pub filters: FilterOptions,
    pub paths: &'a [Vec<u8>],
    pub diff: HistoryDiff,
    pub similarity: crate::SimilarityOptions,
    pub graph: bool,
    pub show_pulls: bool,
    pub pickaxe: Option<&'a [u8]>,
    pub find_object: Option<ObjectId>,
    pub show_trees: bool,
    pub pickaxe_regex: bool,
    pub pickaxe_lines: Option<&'a [u8]>,
    pub line_trace: Option<&'a crate::history_filter::LineTrace>,
    pub pickaxe_all: bool,
    pub follow: bool,
    pub decorate: Decorate,
    pub abbreviation: Option<usize>,
}

#[derive(Clone)]
pub struct FileChange {
    pub path: Vec<u8>,
    pub before: Option<Vec<u8>>,
    pub status: u8,
    pub score: u8,
}

#[derive(Clone, Default)]
pub struct CommitDiff {
    /// A separate merge diff compares just this parent. The header and
    /// pretty placeholders still use all effective parents.
    pub from_parent: Option<ObjectId>,
    /// A combined merge retains its separator even when it has no file rows.
    pub combined: Option<Vec<crate::combined_diff::CombinedPath>>,
    pub patch: Vec<u8>,
    pub stats: Vec<FileStat>,
    /// Content changes from the selected history pairs, after follow and pickaxe.
    /// A pure rename has a selected pair but no content damage.
    pub damage: Option<Vec<(Vec<u8>, usize)>>,
}

impl CommitDiff {
    /// Account for a directory before rendering the same pair, without
    /// requesting line alignment for files or byte damage alone.
    pub(crate) fn history_pair(
        &mut self,
        style: HistoryDiff,
        path: &[u8],
        before: Option<&Version>,
        after: Option<&Version>,
    ) -> HistoryDiff {
        let HistoryDiff::Dirstat { mode, stat, patch } = style else {
            return style;
        };
        if mode != DirstatMode::Lines {
            let entries = self.damage.get_or_insert_default();
            let old = before.map_or(&[][..], |v| v.data.as_slice());
            let new = after.map_or(&[][..], |v| v.data.as_slice());
            if before.is_none() || after.is_none() || old != new {
                let damage = if mode == DirstatMode::Files {
                    1
                } else {
                    crate::diff::change_damage(old, new)
                };
                entries.push((path.to_vec(), damage));
            }
        }
        match (stat || mode == DirstatMode::Lines, patch) {
            (true, true) => HistoryDiff::StatPatch,
            (true, false) => HistoryDiff::Stat,
            (false, true) => HistoryDiff::Patch,
            (false, false) => HistoryDiff::None,
        }
    }
}

#[derive(Clone)]
pub struct FileStat {
    pub path: Vec<u8>,
    pub insertions: usize,
    pub deletions: usize,
    pub binary_sizes: Option<(usize, usize)>,
    pub unchanged_binary: bool,
    pub from: Option<Vec<u8>>,
}

/// Retain the namespace even when short labels omit refs/remotes/.
#[derive(Clone)]
pub struct Decoration {
    pub label: Vec<u8>,
    pub kind: DecorationKind,
}

#[derive(Clone, Copy)]
pub enum DecorationKind {
    Head,
    Branch,
    Remote,
    Tag,
    Stash,
}

#[derive(Clone)]
pub struct HistoryEntry {
    pub id: ObjectId,
    pub abbreviation: String,
    pub source: Vec<u8>,
    pub data: Vec<u8>,
    /// Effective parents for headers and templates, including an empty list
    /// for grafted roots. The original commit remains intact in `data`.
    pub display_parents: Vec<ObjectId>,
    /// Only present when a graph draws fewer edges than the header lists
    /// (for example with --first-parent or range exclusions).
    pub graph_parents: Option<Box<[ObjectId]>>,
    /// Transitions hidden by the diff filter since the previous emitted row.
    pub skipped_graph_rows: Vec<(ObjectId, Box<[ObjectId]>)>,
    pub shallow: bool,
    pub decorations: Vec<Decoration>,
    pub files: Vec<FileChange>,
    pub name_status: bool,
    pub diff: CommitDiff,
    /// A `--boundary`, `--left-right` or `--cherry-mark` marker byte.
    pub mark: Option<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MergeDiff {
    Ordinary,
    /// Keep the combined header, leaving parent rendering to show.
    Show,
    Separate,
    Combined,
    FullCombined,
    Remerge,
}

impl HistoryEntry {
    pub fn set_remerge(&mut self, report: crate::DiffReport, style: HistoryDiff) {
        self.diff = report.diff;
        self.files.clear();
        self.name_status = style == HistoryDiff::NameStatus;
        if matches!(style, HistoryDiff::NameOnly | HistoryDiff::NameStatus) {
            self.files
                .extend(report.raw.into_iter().map(|row| FileChange {
                    path: row.path,
                    before: row.from,
                    status: row.status,
                    score: row.similarity.unwrap_or_default(),
                }));
        }
    }
}

impl From<crate::DiffChange> for FileChange {
    fn from(change: crate::DiffChange) -> Self {
        Self {
            path: change.path,
            status: change.code,
            score: change
                .rename
                .as_ref()
                .map(|pair| pair.score)
                .or(change.dissimilarity)
                .unwrap_or_default(),
            before: change.rename.map(|pair| pair.from),
        }
    }
}

pub enum ShowObject {
    Commit(Box<HistoryEntry>),
    Tag {
        data: Vec<u8>,
    },
    Tree {
        revision: Vec<u8>,
        entries: Vec<(Vec<u8>, bool)>,
    },
    Blob(Vec<u8>),
}

fn history_content(abbreviation: Option<usize>) -> ContentDiff<'static> {
    ContentDiff {
        abbreviation: Some(abbreviation.unwrap_or(7)),
        auto_abbrev: abbreviation.is_none(),
        ..Default::default()
    }
}

/// Diff selection for a commit display, independent of its pretty format.
pub struct ShowDiff<'a> {
    pub style: HistoryDiff,
    pub paths: &'a [Vec<u8>],
    pub similarity: crate::SimilarityOptions,
    pub filter: Option<&'a DiffFilter>,
}

/// Compute exact minimum unique hex prefix lengths (`>= min_abbrev`) for a
/// batch of OIDs in ONE sorted pass over local pack `.idx` files when there
/// are zero loose object shards and no alternates.
///
/// Because every `.idx` OID table is strictly sorted, the longest common hex
/// prefix between `target` and every other object in a pack is attained by
/// `target`'s immediate sorted neighbors in its first-byte fanout bucket
/// (since `min_abbrev >= 4` > 1 nibble, other first-byte buckets cannot extend
/// the collision past 1 nibble). Returns `None` to fall back cleanly to
/// `ReadSession::resolve_prefix_cached` whenever loose shards, alternates,
/// >16 packs, or unexpected `.idx` headers are present.
#[cfg(unix)]
fn batch_unique_abbrev_packed(
    common: &crate::fsx::Anchor,
    hash: crate::store::HashKind,
    ids: &[ObjectId],
    min_abbrev: usize,
) -> Option<Vec<usize>> {
    use std::os::unix::fs::FileExt;

    if ids.is_empty() || min_abbrev < 4 {
        return None;
    }
    if common.lstat(b"objects/info/alternates").ok()?.is_some() {
        return None;
    }
    let objects = common.sub(b"objects").ok()?;
    for (name, _) in objects.read_dir_types(b"").ok()? {
        if name.len() == 2 && name.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
    }
    let pack_dir = objects.sub(b"pack").ok()?;
    let mut idx_names: Vec<Vec<u8>> = pack_dir
        .read_dir_types(b"")
        .ok()?
        .into_iter()
        .filter_map(|(name, _)| name.ends_with(b".idx").then_some(name))
        .collect();
    if idx_names.is_empty() || idx_names.len() > 16 {
        return None;
    }
    idx_names.sort();

    let oid_len = hash.byte_len();
    let hex_len = oid_len * 2;
    let mut sorted: Vec<(ObjectId, usize)> =
        ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    sorted.sort_unstable_by_key(|&(id, _)| id);

    let mut lengths = vec![min_abbrev.min(hex_len); ids.len()];
    const WINDOW: usize = 4096;
    let max_per_win = (WINDOW / oid_len).max(1);
    let mut win_buf = [0u8; WINDOW];
    let mut idx_hdr = [0u8; 8 + 256 * 4];
    let mut nbr_buf = [0u8; 32];

    #[inline]
    fn common_hex_nibbles(a: &[u8], b: &[u8]) -> usize {
        let mut n = 0usize;
        for (&x, &y) in a.iter().zip(b) {
            if x == y {
                n += 2;
            } else {
                if (x >> 4) == (y >> 4) {
                    n += 1;
                }
                break;
            }
        }
        n
    }

    for idx_name in &idx_names {
        let (idx_file, idx_meta) = pack_dir.open_read(idx_name).ok()?;
        let idx_len = idx_meta.len;
        if idx_len < (idx_hdr.len() + 2 * oid_len) as u64 {
            return None;
        }
        if idx_file.read_at(&mut idx_hdr, 0).ok()? != idx_hdr.len()
            || &idx_hdr[..8] != b"\xfftOc\x00\x00\x00\x02"
        {
            return None;
        }
        let fanout = |b: usize| -> usize {
            let at = 8 + b * 4;
            u32::from_be_bytes([
                idx_hdr[at],
                idx_hdr[at + 1],
                idx_hdr[at + 2],
                idx_hdr[at + 3],
            ]) as usize
        };
        let total = fanout(255);
        if total == 0 {
            continue;
        }
        let oids_start = idx_hdr.len() as u64;
        let min_end = (total as u64)
            .checked_mul((oid_len + 8) as u64)?
            .checked_add(oids_start)?
            .checked_add((2 * oid_len) as u64)?;
        if min_end > idx_len {
            return None;
        }

        let mut cached_lo = 0usize;
        let mut cached_count = 0usize;

        for &(id, orig_idx) in &sorted {
            let target = id.as_bytes();
            let b0 = usize::from(target[0]);
            let bucket_lo = if b0 == 0 { 0 } else { fanout(b0 - 1) };
            let bucket_hi = fanout(b0);
            if bucket_lo > bucket_hi || bucket_hi > total {
                return None;
            }
            if bucket_lo == bucket_hi {
                continue;
            }
            let mut lo = bucket_lo;
            let mut hi = bucket_hi;
            let mut lower_bound = None;

            if cached_count > 0 && cached_lo >= bucket_lo && cached_lo + cached_count <= bucket_hi {
                let first_c = &win_buf[..oid_len];
                let last_c = &win_buf[(cached_count - 1) * oid_len..cached_count * oid_len];
                if target >= first_c && target <= last_c {
                    let mut a = 0usize;
                    let mut b = cached_count;
                    while a < b {
                        let mid = a + (b - a) / 2;
                        let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
                        if cand < target {
                            a = mid + 1;
                        } else {
                            b = mid;
                        }
                    }
                    lower_bound = Some(cached_lo + a);
                } else if target > last_c {
                    lo = cached_lo + cached_count;
                }
            }

            let mut first_probe = true;
            while lower_bound.is_none() && lo < hi {
                let count = hi - lo;
                let (win_lo, win_count) = if count <= max_per_win {
                    (lo, count)
                } else if first_probe {
                    first_probe = false;
                    let key = u64::from(u16::from_be_bytes([target[1], target[2]]));
                    let est = bucket_lo + (((bucket_hi - bucket_lo) as u64 * key) >> 16) as usize;
                    let half = max_per_win / 2;
                    let start = est.saturating_sub(half).max(lo).min(hi - max_per_win);
                    (start, max_per_win)
                } else {
                    let mid = lo + count / 2;
                    let half = max_per_win / 2;
                    let start = mid.saturating_sub(half).max(lo).min(hi - max_per_win);
                    (start, max_per_win)
                };
                let byte_len = win_count * oid_len;
                let file_off = oids_start + (win_lo as u64) * (oid_len as u64);
                if idx_file.read_at(&mut win_buf[..byte_len], file_off).ok()? != byte_len {
                    return None;
                }
                cached_lo = win_lo;
                cached_count = win_count;
                let first_c = &win_buf[..oid_len];
                let last_c = &win_buf[(win_count - 1) * oid_len..byte_len];
                if target < first_c {
                    hi = win_lo;
                    continue;
                }
                if target > last_c {
                    lo = win_lo + win_count;
                    continue;
                }
                let mut a = 0usize;
                let mut b = win_count;
                while a < b {
                    let mid = a + (b - a) / 2;
                    let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
                    if cand < target {
                        a = mid + 1;
                    } else {
                        b = mid;
                    }
                }
                lower_bound = Some(win_lo + a);
            }
            let pos = lower_bound.unwrap_or(lo);

            let mut check_row = |row: usize| -> Option<bool> {
                let bytes: &[u8] =
                    if cached_count > 0 && row >= cached_lo && row < cached_lo + cached_count {
                        let rel = (row - cached_lo) * oid_len;
                        &win_buf[rel..rel + oid_len]
                    } else {
                        let off = oids_start + (row as u64) * (oid_len as u64);
                        if idx_file.read_at(&mut nbr_buf[..oid_len], off).ok()? != oid_len {
                            return None;
                        }
                        &nbr_buf[..oid_len]
                    };
                if bytes == target {
                    return Some(true);
                }
                let need = (common_hex_nibbles(target, bytes) + 1).min(hex_len);
                if need > lengths[orig_idx] {
                    lengths[orig_idx] = need;
                }
                Some(false)
            };

            if pos > bucket_lo {
                check_row(pos - 1)?;
            }
            if pos < bucket_hi {
                let exact = check_row(pos)?;
                if exact && pos + 1 < bucket_hi {
                    check_row(pos + 1)?;
                }
            }
        }
    }
    Some(lengths)
}

impl Repository {
    pub fn discover_history(directory: &std::path::Path) -> Result<Self, Error> {
        Ok(Self {
            inner: crate::store::Repository::discover_transport(directory)?,
        })
    }

    /// True when repository-local or worktree config contains `[include]` or
    /// `[includeIf]` directives that require full `config_stack` expansion.
    pub fn has_local_config_includes(&self) -> bool {
        let has_inc = |cfg: &crate::store::config::Config| {
            cfg.entries().iter().any(|entry| {
                entry.section.eq_ignore_ascii_case(b"include")
                    || entry.section.eq_ignore_ascii_case(b"includeif")
            })
        };
        has_inc(self.inner.config()) || self.inner.worktree_config().is_some_and(has_inc)
    }

    /// True when the repository has a partial-clone promisor remote configured.
    pub fn has_promisor_remote(&self) -> bool {
        crate::transport::promisor::configured(&self.inner)
    }

    /// Look up the effective last-wins config entry across already-loaded
    /// external settings (system/global/command) and this repository's local +
    /// worktree config without re-reading any config files from disk.
    ///
    /// Callers must only use this when `overrides` are empty and neither
    /// `external` nor this repository has conditional/local includes.
    pub fn effective_config_entry(
        &self,
        external: &[crate::store::config_stack::Setting],
        section: &[u8],
        subsection: Option<&[u8]>,
        name: &[u8],
    ) -> Option<crate::store::config::Entry> {
        use crate::store::config_stack::Scope;
        let matches = |entry: &crate::store::config::Entry| {
            entry.section.as_ref() == section
                && entry.subsection.as_deref() == subsection
                && entry.name.as_slice() == name
        };
        if let Some(found) = external
            .iter()
            .rev()
            .find(|s| s.scope == Scope::Command && matches(&s.entry))
        {
            return Some(found.entry.clone());
        }
        if let Some(worktree) = self.inner.worktree_config()
            && let Some(found) = worktree.entries().iter().rev().find(|e| matches(e))
        {
            return Some(found.clone());
        }
        if let Some(found) = self
            .inner
            .config()
            .entries()
            .iter()
            .rev()
            .find(|e| matches(e))
        {
            return Some(found.clone());
        }
        external
            .iter()
            .rev()
            .find(|s| matches!(s.scope, Scope::System | Scope::Global) && matches(&s.entry))
            .map(|s| s.entry.clone())
    }

    /// True if a worktree `.mailmap` entry exists as a symlink.
    pub fn worktree_mailmap_is_symlink(&self) -> Result<bool, Error> {
        Ok(self
            .inner
            .worktree_anchor()
            .map(|root| root.lstat(b".mailmap"))
            .transpose()?
            .flatten()
            .is_some_and(|meta| meta.kind == crate::fsx::Kind::Symlink))
    }

    /// Single-session streaming fast path for plain `log -n N --oneline`
    /// (`1 <= N <= 256`, default committer-date order, no diffs, paths, filters,
    /// decorations, notes, color, or graph).
    ///
    /// Opens ONE `ObjectDatabase` / `ReadSession` shared between commit reads,
    /// `auto_abbrev`, and prefix disambiguation, avoiding a second `.idx` open,
    /// commit-graph load, and intermediate `Vec<HistoryEntry>` allocations.
    /// Returns `Ok(true)` when formatted into `out`, or `Ok(false)` (leaving
    /// `out` untouched) when any edge case requires the general history path.
    #[allow(clippy::too_many_arguments)]
    pub fn try_stream_oneline_log(
        &self,
        revisions: &[&BStr],
        first_parent: bool,
        limit: usize,
        abbrev_override: Option<usize>,
        no_abbrev_commit: bool,
        encoding: Encoding,
        effective_core_abbrev: Option<&[u8]>,
        out: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        use std::cmp::Reverse;
        use std::collections::{BinaryHeap, HashSet};
        use std::ops::Range;

        if limit == 0 {
            return Ok(true);
        }
        if limit > 256 || revisions.len() > 1 {
            return Ok(false);
        }
        let target_rev = match revisions {
            [] => None,
            [rev] => {
                let bytes: &[u8] = rev.as_ref();
                if bytes == b"HEAD" {
                    None
                } else if bytes.is_empty()
                    || bytes.starts_with(b"^")
                    || bytes.contains(&b'.')
                    || bytes.contains(&b':')
                {
                    return Ok(false);
                } else {
                    Some(*rev)
                }
            }
            _ => return Ok(false),
        };

        let limits = GraphLimits::default();
        let common = self.common_anchor()?;
        if self.config_bool("core.commitgraph")? != Some(false)
            && let Err(error) = crate::store::commit_graph::WalkGraph::open_query(
                &common.sub(b"objects")?,
                self.object_hash(),
                &[],
            )
            && !matches!(
                error,
                crate::store::Error::Malformed("missing commit-graph chain layer")
            )
        {
            return Err(error.into());
        }
        let mut overrides = self.parent_overrides(&common, limits)?;
        let db = self.inner.object_database()?;
        if db.has_replacements() {
            return Ok(false);
        }
        let mut session = crate::store::odb::ReadSession::new(db);
        let tip: ObjectId = match target_rev {
            None => {
                let refs = self.inner.head_view()?;
                match self.resolve_commit_with_refs(BStr::new(b"HEAD"), &refs, &mut session) {
                    Ok(oid) => oid.into(),
                    Err(_) => return Ok(false),
                }
            }
            Some(rev) => {
                let refs = self.inner.lookup_view()?;
                match self.resolve_commit_with_refs(rev, &refs, &mut session) {
                    Ok(oid) => oid.into(),
                    Err(_) => return Ok(false),
                }
            }
        };

        let hash = self.object_hash();
        let hex_len = hash.byte_len() * 2;
        let min_abbrev = if no_abbrev_commit {
            hex_len
        } else if let Some(n) = abbrev_override {
            n.clamp(4, hex_len)
        } else {
            let configured = effective_core_abbrev
                .map(std::borrow::Cow::Borrowed)
                .or_else(|| self.config_cow("core.abbrev"));
            let explicit = configured
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|value| match value {
                    v if ["no", "false", "off"]
                        .iter()
                        .any(|word| v.eq_ignore_ascii_case(word)) =>
                    {
                        Some(hex_len)
                    }
                    number => crate::store::config_query::parse_integer(number.as_bytes())
                        .ok()
                        .and_then(|n| usize::try_from(n).ok()),
                });
            match explicit {
                Some(n) => n.clamp(4, hex_len),
                None => session.auto_abbrev()?.clamp(4, hex_len),
            }
        };

        struct ParsedOneline {
            data: Vec<u8>,
            parents: Vec<ObjectId>,
            time: i64,
            encoding: Option<Range<usize>>,
            message_start: usize,
        }

        let parse_commit = |data: Vec<u8>,
                            id: ObjectId,
                            overrides: &mut crate::graph::ParentOverrides|
         -> Option<ParsedOneline> {
            let mut parents = Vec::new();
            let mut committer_time = None;
            let mut encoding_range = None;
            let mut saw_tree = false;
            let mut pos = 0usize;
            let mut message_start = None;
            while pos < data.len() {
                let end = data[pos..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(data.len(), |n| pos + n);
                let line = &data[pos..end];
                if line.is_empty() {
                    message_start = Some((end + 1).min(data.len()));
                    break;
                }
                if let Some(rest) = line.strip_prefix(b"tree ") {
                    if rest.len() != hex_len {
                        return None;
                    }
                    saw_tree = true;
                } else if let Some(rest) = line.strip_prefix(b"parent ") {
                    if rest.len() != hex_len {
                        return None;
                    }
                    let oid = crate::store::Oid::from_hex(rest).ok()?;
                    parents.push(oid.into());
                } else if let Some(rest) = line.strip_prefix(b"committer ") {
                    let close = rest.iter().rposition(|&b| b == b'>')?;
                    let after = rest[close + 1..].trim_ascii_start();
                    let digits_end = after
                        .iter()
                        .position(u8::is_ascii_whitespace)
                        .unwrap_or(after.len());
                    let seconds = std::str::from_utf8(&after[..digits_end])
                        .ok()?
                        .parse::<i64>()
                        .ok()?;
                    committer_time = Some(seconds);
                } else if line.starts_with(b"encoding ") {
                    encoding_range = Some((pos + b"encoding ".len())..end);
                }
                if end == data.len() {
                    break;
                }
                pos = end + 1;
            }
            if !saw_tree {
                return None;
            }
            let message_start = message_start?;
            let time = committer_time?;
            let parents = overrides.take_parents(id, parents);
            Some(ParsedOneline {
                data,
                parents,
                time,
                encoding: encoding_range,
                message_start,
            })
        };

        let start_len = out.len();
        let mut nodes: HashMap<ObjectId, ParsedOneline, crate::store::odb::OdbKeyBuildHasher> =
            HashMap::with_capacity_and_hasher(
                limit.saturating_mul(2),
                crate::store::odb::OdbKeyBuildHasher,
            );
        let mut queued: HashSet<ObjectId, crate::store::odb::OdbKeyBuildHasher> =
            HashSet::with_capacity_and_hasher(
                limit.saturating_mul(2),
                crate::store::odb::OdbKeyBuildHasher,
            );
        let mut ready: BinaryHeap<(i64, Reverse<usize>, ObjectId)> =
            BinaryHeap::with_capacity(limit.min(64) + 4);
        let mut edges = 0usize;

        let load_into =
            |id: ObjectId,
             session: &mut crate::store::odb::ReadSession<crate::store::odb::ObjectDatabase>,
             overrides: &mut crate::graph::ParentOverrides,
             nodes: &mut HashMap<ObjectId, ParsedOneline, crate::store::odb::OdbKeyBuildHasher>,
             edges: &mut usize|
             -> Result<Option<i64>, Error> {
                let Ok(obj) = session.read(id.oid()) else {
                    return Ok(None);
                };
                if obj.kind != crate::store::ObjectKind::Commit {
                    return Ok(None);
                }
                let Some(parsed) = parse_commit(obj.data, id, overrides) else {
                    return Ok(None);
                };
                *edges = edges.saturating_add(parsed.parents.len());
                if nodes.len() >= limits.max_commits || *edges > limits.max_parent_links {
                    return Err(store_corrupt("History query limit exceeded"));
                }
                let time = parsed.time;
                nodes.insert(id, parsed);
                Ok(Some(time))
            };

        let Some(tip_time) = load_into(tip, &mut session, &mut overrides, &mut nodes, &mut edges)?
        else {
            return Ok(false);
        };
        queued.insert(tip);
        ready.push((tip_time, Reverse(queued.len()), tip));

        let mut emitted_commits: Vec<(ObjectId, ParsedOneline)> = Vec::with_capacity(limit);
        while emitted_commits.len() < limit
            && let Some((_, _, id)) = ready.pop()
        {
            let Some(parsed) = nodes.remove(&id) else {
                out.truncate(start_len);
                return Ok(false);
            };
            if emitted_commits.len() + 1 < limit {
                let follow_len = if first_parent {
                    parsed.parents.len().min(1)
                } else {
                    parsed.parents.len()
                };
                for &parent in &parsed.parents[..follow_len] {
                    if queued.insert(parent) {
                        let Some(ptime) = load_into(
                            parent,
                            &mut session,
                            &mut overrides,
                            &mut nodes,
                            &mut edges,
                        )?
                        else {
                            out.truncate(start_len);
                            return Ok(false);
                        };
                        ready.push((ptime, Reverse(queued.len()), parent));
                    }
                }
            }
            emitted_commits.push((id, parsed));
        }

        // Batch-compute exact minimum unique abbreviation lengths in ONE sorted
        // `.idx` neighbor pass when there are zero loose object shards and no
        // alternates (eliminates N loose-shard `newfstatat`s + ~3N `.idx` reads).
        let fast_abbrevs: Option<Vec<usize>> = if min_abbrev == hex_len {
            Some(vec![hex_len; emitted_commits.len()])
        } else {
            #[cfg(unix)]
            {
                let ids: Vec<ObjectId> = emitted_commits.iter().map(|(id, _)| *id).collect();
                batch_unique_abbrev_packed(&common, hash, &ids, min_abbrev)
            }
            #[cfg(not(unix))]
            {
                None
            }
        };

        let mut loose = crate::store::odb::LoosePrefixes::default();
        let mut hex_buf = [0u8; 64];
        out.reserve(emitted_commits.len().saturating_mul(80));

        for (idx, (id, parsed)) in emitted_commits.into_iter().enumerate() {
            for (pair, &byte) in hex_buf.as_chunks_mut::<2>().0.iter_mut().zip(id.as_bytes()) {
                *pair = rgit_kernel::oid::hex_byte(byte);
            }
            let chosen = if let Some(lengths) = &fast_abbrevs {
                lengths[idx]
            } else {
                let mut len_ok = hex_len;
                for len in min_abbrev..hex_len {
                    match session.resolve_prefix_cached(&hex_buf[..len], &mut loose) {
                        Ok(Some(found)) if found == id.oid() => {
                            len_ok = len;
                            break;
                        }
                        Ok(_)
                        | Err(crate::store::Error::Malformed("ambiguous abbreviated object ID")) => {
                        }
                        Err(error) => {
                            out.truncate(start_len);
                            return Err(error.into());
                        }
                    }
                }
                len_ok
            };
            out.extend_from_slice(&hex_buf[..chosen]);
            out.push(b' ');

            let commit_enc = parsed.encoding.as_ref().map(|r| &parsed.data[r.clone()]);
            let raw_msg = &parsed.data[parsed.message_start..];
            let msg = if commit_enc.is_some() || encoding != Encoding::Utf8 {
                encoding.convert(commit_enc, raw_msg)
            } else {
                std::borrow::Cow::Borrowed(raw_msg)
            };
            let mut first_line = true;
            for line in subject_lines(&msg) {
                if !first_line {
                    out.push(b' ');
                }
                first_line = false;
                out.extend_from_slice(line);
            }
            out.push(b'\n');
        }
        Ok(true)
    }

    pub fn history_diff(
        &self,
        old: ObjectId,
        new: ObjectId,
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        self.compare_trees(&self.common_anchor()?, Some(old), new, &[], style)
    }

    pub fn history(
        &self,
        revision: &BStr,
        limit: usize,
        paths: &[Vec<u8>],
        diff: HistoryDiff,
        topo: bool,
    ) -> Result<Vec<HistoryEntry>, Error> {
        self.history_filtered(
            &[revision],
            &HistoryOptions {
                walk: RevListOptions {
                    max_count: Some(limit),
                    ..RevListOptions::default()
                },
                filters: FilterOptions::default(),
                paths,
                diff,
                similarity: crate::SimilarityOptions::default(),
                graph: topo,
                show_pulls: false,
                find_object: None,
                show_trees: false,
                pickaxe: None,
                pickaxe_regex: false,
                pickaxe_lines: None,
                line_trace: None,
                pickaxe_all: false,
                follow: false,
                decorate: Decorate::No,
                abbreviation: None,
            },
        )
    }

    /// Classify pairs in the history walker so follow, path limiting and
    /// pickaxe run before the status filter. Render only surviving commits.
    pub fn history_with_diff_filter(
        &self,
        revisions: &[&BStr],
        options: HistoryOptions<'_>,
        mailmap: Option<&crate::mailmap::Mailmap>,
        filter: Option<&DiffFilter>,
        merge: MergeDiff,
    ) -> Result<Vec<HistoryEntry>, Error> {
        self.history_diff_report(revisions, options, mailmap, filter, merge)
            .map(|(entries, _)| entries)
    }

    /// Return the largest skipped rename matrix side even when the final
    /// status filter removes every commit from the output.
    pub fn history_diff_report(
        &self,
        revisions: &[&BStr],
        mut options: HistoryOptions<'_>,
        mailmap: Option<&crate::mailmap::Mailmap>,
        filter: Option<&DiffFilter>,
        merge: MergeDiff,
    ) -> Result<(Vec<HistoryEntry>, crate::RenameWarning), Error> {
        options.similarity.configure_limit(self)?;
        options.similarity.with_rename_warnings(|| {
            self.walk_with_diff_filter(revisions, options, mailmap, filter, merge, None)
        })
    }

    /// Like [`Self::history_diff_report`], while also retaining the warm pack
    /// reader and verified commit->tree map for raw combined merge rendering.
    pub fn history_diff_report_with_combined(
        &self,
        revisions: &[&BStr],
        mut options: HistoryOptions<'_>,
        mailmap: Option<&crate::mailmap::Mailmap>,
        filter: Option<&DiffFilter>,
        merge: MergeDiff,
    ) -> Result<
        (
            Vec<HistoryEntry>,
            crate::RenameWarning,
            Option<crate::combined_diff::CombinedContext>,
        ),
        Error,
    > {
        options.similarity.configure_limit(self)?;
        let mut combined_ctx = None;
        let (entries, warning) = options.similarity.with_rename_warnings(|| {
            self.walk_with_diff_filter(
                revisions,
                options,
                mailmap,
                filter,
                merge,
                Some(&mut combined_ctx),
            )
        })?;
        Ok((entries, warning, combined_ctx))
    }

    fn walk_with_diff_filter(
        &self,
        revisions: &[&BStr],
        mut options: HistoryOptions<'_>,
        mailmap: Option<&crate::mailmap::Mailmap>,
        filter: Option<&DiffFilter>,
        merge: MergeDiff,
        combined_ctx: Option<&mut Option<crate::combined_diff::CombinedContext>>,
    ) -> Result<Vec<HistoryEntry>, Error> {
        let style = options.diff;
        let merge = if merge == MergeDiff::Separate && options.walk.first_parent {
            MergeDiff::Ordinary
        } else {
            merge
        };
        if merge == MergeDiff::Separate && !options.paths.is_empty() && !options.follow {
            // A matching change against any parent makes the merge visible.
            options.walk.full_history = true;
        }
        let selection = ShowDiff {
            style,
            paths: options.paths,
            similarity: options.similarity,
            filter,
        };
        let Some(filter) = filter else {
            let mut entries = match self.bounded_history(revisions, &options, mailmap)? {
                Some(entries) => entries,
                None => self.history_filtered_for_log_with_combined(
                    revisions,
                    &options,
                    mailmap,
                    merge == MergeDiff::Separate,
                    combined_ctx,
                )?,
            };
            if merge == MergeDiff::Separate && style != HistoryDiff::None {
                let mut sections = Vec::with_capacity(entries.len());
                for entry in entries {
                    if entry.display_parents.len() > 1 {
                        let pairs = self.merge_sections(&entry, &selection, &options)?;
                        if !pairs.is_empty() {
                            sections.extend(pairs);
                            continue;
                        }
                    }
                    // Even a merge identical to every parent has a header.
                    sections.push(entry);
                }
                return Ok(sections);
            }
            for entry in &mut entries {
                if entry.display_parents.len() < 2 {
                    continue;
                }
                match merge {
                    MergeDiff::Ordinary | MergeDiff::Separate | MergeDiff::Show => break,
                    MergeDiff::Combined | MergeDiff::FullCombined => {
                        entry.files.clear();
                        if selection.style != HistoryDiff::None {
                            entry.diff = self.log_combined_diff(
                                entry,
                                &selection,
                                options.abbreviation,
                                merge,
                            )?;
                        }
                    }
                    MergeDiff::Remerge => {
                        if let Some(report) =
                            self.remerge_diff(entry.id, options.paths, None, style)?
                        {
                            entry.set_remerge(report, style);
                        }
                    }
                }
            }
            return Ok(entries);
        };
        if options.line_trace.is_some() {
            return Err(Error::UnsupportedCapability(
                "--diff-filter with line history",
            ));
        }
        options.diff = HistoryDiff::NameStatus;
        let limit = options.walk.max_count.unwrap_or(usize::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Double only the ordinary walk prefix. Boundary rows are extra output
        // and --reverse caps its input before applying the status filter.
        let mut entries = 'prefix: loop {
            let rows = self.history_filtered_for_log(
                revisions,
                &options,
                mailmap,
                merge == MergeDiff::Separate,
            )?;
            let is_boundary =
                |entry: &HistoryEntry| options.walk.boundary && entry.mark == Some(b'-');
            let candidates = rows.iter().filter(|row| !is_boundary(row)).count();
            let mut seen = 0;
            let mut matched = 0;
            let mut kept = Vec::new();
            let mut skipped = Vec::new();
            for mut entry in rows {
                let boundary = is_boundary(&entry);
                seen += usize::from(!boundary);
                let mut sections = Vec::new();
                let selected = match merge {
                    MergeDiff::Separate if entry.display_parents.len() > 1 => {
                        sections = self.merge_sections(&entry, &selection, &options)?;
                        !sections.is_empty()
                    }
                    // The combined header survives even an empty intersection.
                    MergeDiff::Combined | MergeDiff::FullCombined | MergeDiff::Show
                        if entry.display_parents.len() > 1 =>
                    {
                        true
                    }
                    MergeDiff::Remerge if entry.display_parents.len() > 1 => {
                        let Some(report) =
                            self.remerge_diff(entry.id, options.paths, Some(filter), style)?
                        else {
                            continue;
                        };
                        let changed = !report.raw.is_empty();
                        entry.set_remerge(report, style);
                        changed
                    }
                    _ if boundary
                        && (entry.display_parents.len() < 2 || options.walk.first_parent) =>
                    {
                        // The walk appends boundary commits without diff pairs.
                        let report = self.selected_commit_diff(
                            entry.id,
                            &entry.display_parents,
                            &ShowDiff {
                                style: HistoryDiff::NameStatus,
                                ..selection
                            },
                            options.abbreviation,
                            Default::default(),
                        )?;
                        entry.files = report.entries.into_iter().map(FileChange::from).collect();
                        !entry.files.is_empty()
                    }
                    _ => {
                        filter.retain(&mut entry.files, |file| {
                            DiffFilter::pair_status(file.status, Some(file.score))
                        });
                        !entry.files.is_empty()
                    }
                };
                if !selected {
                    if options.graph {
                        skipped.push((
                            entry.id,
                            entry
                                .graph_parents
                                .unwrap_or_else(|| entry.display_parents.into_boxed_slice()),
                        ));
                    }
                    continue;
                }
                if let Some(first) = sections.first_mut() {
                    first.skipped_graph_rows = std::mem::take(&mut skipped);
                    kept.extend(sections);
                } else {
                    entry.skipped_graph_rows = std::mem::take(&mut skipped);
                    kept.push(entry);
                }
                // A page counts commits, even when several parents matched.
                matched += usize::from(!boundary);
                if !boundary && matched == limit {
                    if !options.walk.boundary {
                        break;
                    }
                    if seen < candidates {
                        // Ask the walker for the boundary of the actual page,
                        // not the boundary of the larger search prefix.
                        options.walk.max_count = Some(seen);
                        continue 'prefix;
                    }
                }
            }
            if matched >= limit
                || options.walk.reverse
                || options.walk.max_count != Some(candidates)
            {
                break kept;
            }
            options.walk.max_count = candidates.checked_mul(2);
        };
        for entry in &mut entries {
            entry.name_status = style == HistoryDiff::NameStatus;
            if entry.display_parents.len() > 1 && merge != MergeDiff::Ordinary {
                if matches!(merge, MergeDiff::Combined | MergeDiff::FullCombined) {
                    entry.files.clear();
                    entry.diff =
                        self.log_combined_diff(entry, &selection, options.abbreviation, merge)?;
                }
                continue;
            }
            if matches!(style, HistoryDiff::NameOnly | HistoryDiff::NameStatus) {
                continue;
            }
            if style != HistoryDiff::None {
                let pickaxe = crate::history_filter::PickaxeOptions {
                    object: options.find_object,
                    needle: options.pickaxe,
                    regex: options.pickaxe_regex,
                    lines: options.pickaxe_lines,
                    all: options.pickaxe_all,
                };
                // --follow has already walked back through renames. Use the
                // names at this commit, including the source of a rename.
                let followed;
                let paths = if options.follow {
                    followed = entry
                        .files
                        .iter()
                        .flat_map(|file| file.before.iter().chain(std::iter::once(&file.path)))
                        .map(|path| [b":(literal)".as_slice(), path].concat())
                        .collect::<Vec<_>>();
                    &followed[..]
                } else {
                    options.paths
                };
                let selected = ShowDiff {
                    style,
                    paths,
                    similarity: options.similarity,
                    filter: Some(filter),
                };
                entry.diff = self
                    .selected_commit_diff(
                        entry.id,
                        &entry.display_parents,
                        &selected,
                        options.abbreviation,
                        pickaxe,
                    )?
                    .diff;
            }
            entry.files.clear();
        }
        Ok(entries)
    }

    fn merge_sections(
        &self,
        entry: &HistoryEntry,
        selection: &ShowDiff<'_>,
        options: &HistoryOptions<'_>,
    ) -> Result<Vec<HistoryEntry>, Error> {
        let mut sections = Vec::new();
        let reports = self.parent_reports(
            entry,
            selection,
            false,
            history_content(options.abbreviation),
            false,
            crate::history_filter::PickaxeOptions {
                object: options.find_object,
                needle: options.pickaxe,
                regex: options.pickaxe_regex,
                lines: options.pickaxe_lines,
                all: options.pickaxe_all,
            },
        )?;
        for report in reports {
            let mut section = entry.clone();
            section.diff = report.diff;
            section.name_status = selection.style == HistoryDiff::NameStatus;
            if matches!(
                selection.style,
                HistoryDiff::NameOnly | HistoryDiff::NameStatus
            ) {
                section.files = report.entries.into_iter().map(FileChange::from).collect();
            }
            sections.push(section);
        }
        Ok(sections)
    }

    fn log_combined_diff(
        &self,
        entry: &HistoryEntry,
        selection: &ShowDiff<'_>,
        abbreviation: Option<usize>,
        merge: MergeDiff,
    ) -> Result<CommitDiff, Error> {
        // Directory damage, like --stat, compares the merge to its
        // first parent. Only the patch intersects all parent changes.
        if let HistoryDiff::Dirstat { mode, stat, patch } = selection.style {
            let mut diff = self
                .selected_commit_diff(
                    entry.id,
                    &entry.display_parents[..1],
                    &ShowDiff {
                        style: HistoryDiff::Dirstat {
                            mode,
                            stat,
                            patch: false,
                        },
                        ..*selection
                    },
                    abbreviation,
                    Default::default(),
                )?
                .diff;
            if patch {
                let combined = self.log_combined_diff(
                    entry,
                    &ShowDiff {
                        style: HistoryDiff::Patch,
                        ..*selection
                    },
                    abbreviation,
                    merge,
                )?;
                diff.patch = combined.patch;
                diff.combined = combined.combined;
            }
            return Ok(diff);
        }
        if merge != MergeDiff::FullCombined
            || !matches!(selection.style, HistoryDiff::Patch | HistoryDiff::StatPatch)
        {
            return self.combined_history_diff(entry, selection, abbreviation);
        }
        let mut diff = if selection.style == HistoryDiff::StatPatch {
            self.combined_history_diff(
                entry,
                &ShowDiff {
                    style: HistoryDiff::Stat,
                    ..*selection
                },
                abbreviation,
            )?
        } else {
            CommitDiff::default()
        };
        let parents: Vec<_> = entry
            .display_parents
            .iter()
            .map(ToString::to_string)
            .collect();
        let parents: Vec<_> = parents.iter().map(|id| BStr::new(id.as_bytes())).collect();
        let rows = self.combined_rows_with_options(
            BStr::new(entry.id.to_string().as_bytes()),
            &parents,
            &crate::diff_plumbing::TreeDiffOptions {
                recursive: true,
                paths: selection.paths,
                renames: selection.similarity.history_threshold(),
                similarity: selection.similarity,
                filter: selection.filter,
                ..Default::default()
            },
        )?;
        diff.combined = Some(Vec::new());
        diff.patch = self.combined_patch(
            &rows,
            false,
            &ContentDiff {
                abbreviation: Some(abbreviation.unwrap_or(7)),
                ..Default::default()
            },
        )?;
        Ok(diff)
    }

    fn selected_commit_diff(
        &self,
        id: ObjectId,
        parents: &[ObjectId],
        selection: &ShowDiff<'_>,
        abbreviation: Option<usize>,
        pickaxe: crate::history_filter::PickaxeOptions<'_>,
    ) -> Result<crate::DiffReport, Error> {
        self.commit_comparison(
            id,
            parents.first().copied(),
            selection,
            history_content(abbreviation),
            false,
            pickaxe,
        )
    }

    /// A later change to combined or remerge presentation doesn't undo
    /// the path selection requested by -m.
    pub fn show_merge_matches_paths(
        &self,
        entry: &HistoryEntry,
        paths: &[Vec<u8>],
        first_parent: bool,
    ) -> Result<bool, Error> {
        let mut changes = crate::history_filter::TreeChanges::new(self)?;
        let tree = Commit::parse(&entry.data, self.object_hash())?.tree;
        for &parent in &entry.display_parents {
            let (_, data) = changes.objects.read(parent)?;
            let old = Commit::parse(&data, self.object_hash())?.tree;
            if !changes.between(Some(old), tree, paths)?.is_empty() {
                return Ok(true);
            }
            if first_parent {
                break;
            }
        }
        Ok(false)
    }

    /// Combined summaries describe the first-parent pairs, even when
    /// the patch which follows has no paths common to every parent.
    pub fn show_combined_summary(
        &self,
        entry: &HistoryEntry,
        selection: &ShowDiff<'_>,
        abbreviation: Option<usize>,
        full: bool,
    ) -> Result<crate::DiffReport, Error> {
        let (style, patch) = match selection.style {
            HistoryDiff::StatPatch => (HistoryDiff::Stat, true),
            HistoryDiff::Patch => (HistoryDiff::None, true),
            HistoryDiff::Dirstat { mode, stat, patch } => (
                HistoryDiff::Dirstat {
                    mode,
                    stat,
                    patch: false,
                },
                patch,
            ),
            other => (other, false),
        };
        let mut report = self.commit_comparison(
            entry.id,
            entry.display_parents.first().copied(),
            &ShowDiff {
                style,
                ..*selection
            },
            history_content(abbreviation),
            true,
            Default::default(),
        )?;
        if patch {
            report.diff.patch = self
                .log_combined_diff(
                    entry,
                    &ShowDiff {
                        style: HistoryDiff::Patch,
                        ..*selection
                    },
                    abbreviation,
                    if full {
                        MergeDiff::FullCombined
                    } else {
                        MergeDiff::Combined
                    },
                )?
                .patch;
        }
        Ok(report)
    }

    /// Compare each effective parent independently. Keep the full parent
    /// list on the commit for pretty formats, even with --first-parent.
    pub fn show_diff_sections(
        &self,
        entry: &HistoryEntry,
        selection: &ShowDiff<'_>,
        first_parent: bool,
        content: ContentDiff<'_>,
        raw: bool,
    ) -> Result<Vec<crate::DiffReport>, Error> {
        let mut reports = self.parent_reports(
            entry,
            selection,
            first_parent,
            content,
            raw,
            Default::default(),
        )?;
        // Without path or status selection, even an empty commit (or a
        // merge identical to every parent) gets one ordinary header.
        if reports.is_empty() && selection.paths.is_empty() && selection.filter.is_none() {
            reports.push(crate::DiffReport::default());
        }
        Ok(reports)
    }

    fn parent_reports(
        &self,
        entry: &HistoryEntry,
        selection: &ShowDiff<'_>,
        first_parent: bool,
        content: ContentDiff<'_>,
        raw: bool,
        pickaxe: crate::history_filter::PickaxeOptions<'_>,
    ) -> Result<Vec<crate::DiffReport>, Error> {
        let mut reports = Vec::new();
        let parents = &entry.display_parents;
        let split = !first_parent && parents.len() > 1;
        // A split history walk has already selected this section's parent.
        if raw
            && split
            && let Some(parent) = entry.diff.from_parent
        {
            let mut report =
                self.commit_comparison(entry.id, Some(parent), selection, content, raw, pickaxe)?;
            report.diff.from_parent = Some(parent);
            return Ok(vec![report]);
        }
        // A root has a single comparison against the empty tree.
        for index in 0..if split { parents.len() } else { 1 } {
            let parent = parents.get(index).copied();
            let mut report =
                self.commit_comparison(entry.id, parent, selection, content, raw, pickaxe)?;
            if !report.entries.is_empty() {
                if split {
                    report.diff.from_parent = parent;
                }
                reports.push(report);
            }
        }
        Ok(reports)
    }

    fn commit_comparison(
        &self,
        id: ObjectId,
        parent: Option<ObjectId>,
        selection: &ShowDiff<'_>,
        content: ContentDiff<'_>,
        raw: bool,
        pickaxe: crate::history_filter::PickaxeOptions<'_>,
    ) -> Result<crate::DiffReport, Error> {
        let base = parent.unwrap_or_else(|| ObjectId::empty_tree(self.object_hash()));
        let style = match selection.style {
            HistoryDiff::NameOnly | HistoryDiff::NameStatus => HistoryDiff::None,
            HistoryDiff::Dirstat { patch: true, .. } => HistoryDiff::StatPatch,
            HistoryDiff::Dirstat { .. } => HistoryDiff::Stat,
            style => style,
        };
        let mut report = self.diff_report(
            crate::DiffSource::TreesById(base, id),
            selection.paths,
            &crate::DiffRequest {
                style,
                pickaxe,
                relative: b"",
                renames: selection.similarity.history_threshold(),
                similarity: selection.similarity,
                filter: selection.filter.unwrap_or(&DiffFilter::default()),
                content,
                dirstat_changes: matches!(selection.style, HistoryDiff::Dirstat { .. }),
                raw,
                order: Default::default(),
                check: false,
                submodule: crate::submodule::SubmoduleFormat::Short,
                ignore_submodules: None,
                whitespace: None,
                combined: Default::default(),
            },
        )?;
        if let HistoryDiff::Dirstat { mode, .. } = selection.style {
            if mode == DirstatMode::Files {
                for (_, count) in &mut report.damage {
                    *count = 1;
                }
            }
            report.diff.damage = Some(std::mem::take(&mut report.damage));
        }
        Ok(report)
    }

    pub fn show_object(
        &self,
        revision: &BStr,
        diff: HistoryDiff,
    ) -> Result<Vec<ShowObject>, Error> {
        self.show_object_formatted(revision, diff, Decorate::No, None)
    }

    pub fn show_object_formatted(
        &self,
        revision: &BStr,
        diff: HistoryDiff,
        decorate: Decorate,
        abbreviation: Option<usize>,
    ) -> Result<Vec<ShowObject>, Error> {
        self.show_object_with_similarity(
            revision,
            diff,
            decorate,
            abbreviation,
            crate::SimilarityOptions::default(),
        )
    }

    pub fn show_object_with_similarity(
        &self,
        revision: &BStr,
        diff: HistoryDiff,
        decorate: Decorate,
        abbreviation: Option<usize>,
        similarity: crate::SimilarityOptions,
    ) -> Result<Vec<ShowObject>, Error> {
        self.show_object_with_paths(revision, diff, decorate, abbreviation, similarity, &[])
    }

    pub fn show_object_with_paths(
        &self,
        revision: &BStr,
        diff: HistoryDiff,
        decorate: Decorate,
        abbreviation: Option<usize>,
        similarity: crate::SimilarityOptions,
        paths: &[Vec<u8>],
    ) -> Result<Vec<ShowObject>, Error> {
        self.show_object_selected(
            revision,
            decorate,
            abbreviation,
            ShowDiff {
                style: diff,
                paths,
                similarity,
                filter: None,
            },
        )
    }

    pub fn show_object_selected(
        &self,
        revision: &BStr,
        decorate: Decorate,
        abbreviation: Option<usize>,
        selection: ShowDiff<'_>,
    ) -> Result<Vec<ShowObject>, Error> {
        self.show_object_report(revision, decorate, abbreviation, selection)
            .map(|(objects, _)| objects)
    }

    /// Include the rename warning for a filtered or empty object display.
    pub fn show_object_report(
        &self,
        revision: &BStr,
        decorate: Decorate,
        abbreviation: Option<usize>,
        selection: ShowDiff<'_>,
    ) -> Result<(Vec<ShowObject>, crate::RenameWarning), Error> {
        self.show_object_filtered_report(revision, decorate, abbreviation, selection, None)
    }

    /// Apply commit predicates after peeling and before reading any diff inputs.
    pub fn show_object_filtered_report(
        &self,
        revision: &BStr,
        decorate: Decorate,
        abbreviation: Option<usize>,
        mut selection: ShowDiff<'_>,
        predicate: Option<(&mut crate::history_filter::Filter, &crate::mailmap::Mailmap)>,
    ) -> Result<(Vec<ShowObject>, crate::RenameWarning), Error> {
        selection.similarity.configure_limit(self)?;
        selection.similarity.with_rename_warnings(|| {
            self.show_selected(revision, decorate, abbreviation, selection, predicate)
        })
    }

    fn show_selected(
        &self,
        revision: &BStr,
        decorate: Decorate,
        abbreviation: Option<usize>,
        selection: ShowDiff<'_>,
        predicate: Option<(&mut crate::history_filter::Filter, &crate::mailmap::Mailmap)>,
    ) -> Result<Vec<ShowObject>, Error> {
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut shown = Vec::new();
        let mut id =
            if let Some(spec) = revision.strip_prefix(b":").filter(|s| !s.starts_with(b"/")) {
                let (stage, path) = match spec {
                    [digit @ b'0'..=b'3', b':', path @ ..] => (u32::from(*digit - b'0'), path),
                    _ => (0, spec),
                };
                self.index_entries()?
                    .into_iter()
                    .find(|row| row.stage == stage && row.path == path)
                    .ok_or_else(|| Error::MissingDiffPath(path.to_vec()))?
                    .id
            } else {
                self.resolve(revision)?
            };
        let mut label = revision.to_vec();
        for _ in 0..64 {
            let (kind, data) = objects.read(id)?;
            match kind {
                ObjectKind::Commit => {
                    if let Some((filter, map)) = predicate {
                        let commit = Commit::parse(&data, id.kind())?;
                        let time = commit.committer.seconds;
                        if filter.too_old(time)
                            || !filter.within_date_filter(time)
                            || !filter.matches_with_mailmap(&commit, Some(map))?
                        {
                            return Ok(Vec::new());
                        }
                    }
                    let mut overrides = self.parent_overrides(&common, GraphLimits::default())?;
                    let parents =
                        overrides.take_parents(id, commit_parents(&data, self.object_hash())?);
                    let Some(mut entry) =
                        self.history_entry(id, data, parents, &selection, abbreviation)?
                    else {
                        return Ok(Vec::new());
                    };
                    entry.shallow = overrides.is_shallow(id);
                    entry.source = revision.to_vec();
                    entry.decorations = self
                        .history_decorations(decorate)?
                        .remove(&id)
                        .unwrap_or_default();
                    shown.push(ShowObject::Commit(Box::new(entry)));
                }
                ObjectKind::Tag => {
                    id = object_link(&data, b"object ", self.object_hash())?;
                    label = id.to_string().into_bytes();
                    shown.push(ShowObject::Tag { data });
                    continue;
                }
                ObjectKind::Blob => shown.push(ShowObject::Blob(data)),
                ObjectKind::Tree => {
                    let entries = decode_tree(&data, self.object_hash())?
                        .into_iter()
                        .map(|entry| {
                            (
                                entry.name.to_vec(),
                                entry.mode == rgit_kernel::tree::TreeMode::Tree,
                            )
                        })
                        .collect();
                    shown.push(ShowObject::Tree {
                        revision: label,
                        entries,
                    });
                }
            }
            return Ok(shown);
        }
        Err(Error::PeelLimit)
    }

    fn history_entry(
        &self,
        id: ObjectId,
        data: Vec<u8>,
        parents: Vec<ObjectId>,
        selection: &ShowDiff<'_>,
        abbreviation: Option<usize>,
    ) -> Result<Option<HistoryEntry>, Error> {
        let ShowDiff {
            style,
            paths,
            similarity,
            filter,
        } = *selection;
        let mut abbreviations = self.abbreviations(abbreviation)?;
        let (diff, files) = if parents.len() > 1 {
            // The caller renders the intersection of all parents.
            (CommitDiff::default(), Vec::new())
        } else if filter.is_some()
            || (!similarity.active()
                && matches!(
                    style,
                    HistoryDiff::Stat | HistoryDiff::StatPatch | HistoryDiff::Patch
                ))
        {
            let report = self.selected_commit_diff(
                id,
                &parents,
                selection,
                abbreviation,
                Default::default(),
            )?;
            if (filter.is_some() || !paths.is_empty()) && report.entries.is_empty() {
                return Ok(None);
            }
            let files = if matches!(style, HistoryDiff::NameOnly | HistoryDiff::NameStatus) {
                report.entries.into_iter().map(FileChange::from).collect()
            } else {
                Vec::new()
            };
            (report.diff, files)
        } else if style != HistoryDiff::None || !paths.is_empty() {
            let mut changes = crate::history_filter::TreeChanges::new(self)?;
            let tree = Commit::parse(&data, self.object_hash())?.tree;
            let old = parents
                .first()
                .map(|id| {
                    let (_, parent) = changes.objects.read(*id)?;
                    Ok::<_, Error>(Commit::parse(&parent, self.object_hash())?.tree)
                })
                .transpose()?;
            let mut rows = changes.between(old, tree, paths)?;
            if !paths.is_empty() && rows.is_empty() {
                return Ok(None);
            }
            if similarity.active() {
                crate::history_filter::render_classified_history(
                    self,
                    &mut changes.objects,
                    rows,
                    old,
                    style,
                    similarity,
                )?
            } else if style == HistoryDiff::None {
                (CommitDiff::default(), Vec::new())
            } else {
                let renames = if similarity.history_threshold().is_some() {
                    changes.renames(&rows)?
                } else {
                    Default::default()
                };
                for (path, rename) in &renames {
                    let before = rows.remove(&rename.from).and_then(|row| row.before);
                    if let Some(row) = rows.get_mut(path) {
                        row.before = before;
                    }
                }
                crate::history_filter::render_history_diff(
                    &mut changes.objects,
                    rows,
                    &renames,
                    style,
                    Some(&mut abbreviations),
                )?
            }
        } else {
            (CommitDiff::default(), Vec::new())
        };
        Ok(Some(HistoryEntry {
            id,
            abbreviation: abbreviations.abbreviate(id)?,
            source: Vec::new(),
            data,
            display_parents: parents,
            graph_parents: None,
            skipped_graph_rows: Vec::new(),
            shallow: false,
            decorations: Vec::new(),
            files,
            name_status: style == HistoryDiff::NameStatus,
            diff,
            mark: None,
        }))
    }

    pub fn abbreviate(&self, id: ObjectId) -> Result<String, Error> {
        self.abbreviate_to(id, None)
    }

    pub fn abbreviate_to(&self, id: ObjectId, length: Option<usize>) -> Result<String, Error> {
        self.abbreviations(length)?.abbreviate(id)
    }

    pub fn abbreviations(&self, length: Option<usize>) -> Result<Abbreviations, Error> {
        self.abbreviations_for(length, None)
    }

    /// Create an abbreviation view tuned for an expected number of lookups.
    /// Small bounded pages avoid eagerly promoting an entire pack `.idx`
    /// table into RAM on a separate read session.
    pub(crate) fn abbreviations_for(
        &self,
        length: Option<usize>,
        expected: Option<usize>,
    ) -> Result<Abbreviations, Error> {
        let configured = self.config_cow("core.abbrev");
        let length = length.or_else(|| {
            configured
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|value| match value {
                    v if ["no", "false", "off"]
                        .iter()
                        .any(|word| v.eq_ignore_ascii_case(word)) =>
                    {
                        Some(usize::MAX)
                    }
                    number => crate::store::config_query::parse_integer(number.as_bytes())
                        .ok()
                        .and_then(|n| usize::try_from(n).ok()),
                })
        });
        // A full-width view never resolves prefixes unless the caller
        // later overrides its width via abbreviate_to.
        let (length, session) =
            if let Some(n) = length.filter(|&n| n >= self.object_hash().byte_len() * 2) {
                (n, AbbrevSession::Deferred(Box::new(self.inner.clone())))
            } else {
                let mut reader = crate::store::odb::ReadSession::new(self.inner.object_database()?);
                let long_walk = expected.is_none_or(|count| count > 256);
                if long_walk {
                    reader.expect_long_walk();
                }
                let n = match length {
                    Some(n) => n,
                    None => reader.auto_abbrev()?,
                };
                #[cfg(unix)]
                if long_walk {
                    reader.prepare_parallel_reads(4096);
                }
                (n, AbbrevSession::Open(Box::new(reader)))
            };
        Ok(Abbreviations {
            session,
            loose: crate::store::odb::LoosePrefixes::default(),
            cache: HashMap::new(),
            length,
        })
    }

    pub(crate) fn compare_trees(
        &self,
        common: &Anchor,
        old: Option<ObjectId>,
        new: ObjectId,
        paths: &[Vec<u8>],
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        let old = old
            .map(|id| self.tree_entries_at(common, id))
            .transpose()?
            .unwrap_or_default();
        let new = self.tree_entries_at(common, new)?;
        self.compare_entries(common, old, new, paths, style)
    }

    /// Stash untracked files are a separate root tree. Combine entries
    /// before formatting so ordering and diffstat totals span both trees.
    pub(crate) fn stash_diff(
        &self,
        tracked: Option<(ObjectId, ObjectId)>,
        extra: Option<ObjectId>,
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        let common = self.common_anchor()?;
        let (old, mut new) = match tracked {
            Some((base, entry)) => (
                self.tree_entries_at(&common, base)?,
                self.tree_entries_at(&common, entry)?,
            ),
            None => (Vec::new(), Vec::new()),
        };
        if let Some(extra) = extra {
            new.extend(self.tree_entries_at(&common, extra)?);
        }
        self.compare_entries(&common, old, new, &[], style)
    }

    fn compare_entries(
        &self,
        common: &Anchor,
        old: Vec<IndexEntry>,
        new: Vec<IndexEntry>,
        paths: &[Vec<u8>],
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        let map = |entries: Vec<IndexEntry>| {
            entries
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect::<BTreeMap<_, _>>()
        };
        let (old, new) = (map(old), map(new));
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let mut selected = BTreeSet::new();
        for path in old.keys().chain(new.keys()) {
            if specs.is_match(path)? {
                selected.insert(path);
            }
        }
        let paths = selected;
        let mut result = CommitDiff::default();
        let mut objects = InspectionObjects::new(self, common)?;
        objects.expect_long_walk();
        objects.prefetch(paths.iter().flat_map(|path| {
            let (old, new) = (old.get(*path), new.get(*path));
            [old, new]
                .into_iter()
                .flatten()
                .filter(move |entry| old != new && entry.mode != 0o160000)
                .map(|entry| entry.id)
        }))?;
        for path in paths {
            let (old, new) = (old.get(path), new.get(path));
            if old == new {
                continue;
            }
            let mut version = |entry: &IndexEntry| {
                if entry.mode == 0o160000 {
                    return Err(Error::UnsupportedCapability("gitlink history diff"));
                }
                let (kind, data) = objects.read(entry.id)?;
                if kind != ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual: kind,
                    });
                }
                Ok(Version {
                    mode: entry.mode,
                    id: entry.id,
                    data,
                })
            };
            let (old, new) = (
                old.map(&mut version).transpose()?,
                new.map(&mut version).transpose()?,
            );
            if style == HistoryDiff::Patch {
                if old
                    .as_ref()
                    .zip(new.as_ref())
                    .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
                {
                    render_patch(&mut result.patch, path, old.as_ref(), None)?;
                    render_patch(&mut result.patch, path, None, new.as_ref())?;
                } else {
                    render_patch(&mut result.patch, path, old.as_ref(), new.as_ref())?;
                }
            } else {
                result
                    .stats
                    .push(file_stat(path.clone(), old.as_ref(), new.as_ref()));
            }
        }
        Ok(result)
    }
}

/// A command-local view of object names for repeated unique abbreviations.
/// Each loose fanout is listed and sorted at most once per view, and resolved
/// prefixes are cached per `(id, min_length, allow_absent)` tuple.
pub struct Abbreviations {
    session: AbbrevSession,
    loose: crate::store::odb::LoosePrefixes,
    cache: HashMap<(ObjectId, usize, bool), String>,
    pub(crate) length: usize,
}

enum AbbrevSession {
    Deferred(Box<crate::store::Repository>),
    Open(Box<crate::store::odb::ReadSession<crate::store::odb::ObjectDatabase>>),
}

impl Abbreviations {
    pub fn abbreviate(&mut self, id: ObjectId) -> Result<String, Error> {
        self.prefix(id, self.length, false)
    }

    /// Append the abbreviated hex ID of `id` directly into `out` using a
    /// stack-allocated hex buffer, avoiding per-commit `String` allocations
    /// and bounding the internal cache for streaming history walks.
    pub fn abbreviate_into(&mut self, id: ObjectId, out: &mut Vec<u8>) -> Result<(), Error> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let oid = id.oid();
        let raw = oid.as_bytes();
        let hex_len = raw.len() * 2;
        let mut hex = [0u8; 64];
        for (i, &b) in raw.iter().enumerate() {
            hex[2 * i] = HEX[(b >> 4) as usize];
            hex[2 * i + 1] = HEX[(b & 0x0f) as usize];
        }
        let min = self.length.clamp(4, hex_len);
        if min == hex_len {
            out.extend_from_slice(&hex[..hex_len]);
            return Ok(());
        }
        let key = (id, min, false);
        if let Some(cached) = self.cache.get(&key) {
            out.extend_from_slice(cached.as_bytes());
            return Ok(());
        }
        if let AbbrevSession::Deferred(repo) = &self.session {
            let mut session = crate::store::odb::ReadSession::new(repo.object_database()?);
            session.expect_long_walk();
            self.session = AbbrevSession::Open(Box::new(session));
        }
        let AbbrevSession::Open(session) = &mut self.session else {
            return Err(Error::Injected("missing abbreviation reader"));
        };
        let mut chosen = hex_len;
        for len in min..hex_len {
            match session.resolve_prefix_cached(&hex[..len], &mut self.loose) {
                Ok(Some(found)) if found == id.oid() => {
                    chosen = len;
                    break;
                }
                Ok(_) | Err(crate::store::Error::Malformed("ambiguous abbreviated object ID")) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let slice = &hex[..chosen];
        out.extend_from_slice(slice);
        if self.cache.len() < 8192
            && let Ok(text) = std::str::from_utf8(slice)
        {
            self.cache.insert(key, text.to_owned());
        }
        Ok(())
    }

    /// Abbreviate `id` to at least `length` hex characters (or this view's
    /// default length when `None`), reusing the shared ODB catalog and loose
    /// fanout cache.
    pub fn abbreviate_to(&mut self, id: ObjectId, length: Option<usize>) -> Result<String, Error> {
        self.prefix(id, length.unwrap_or(self.length), false)
    }

    /// A worktree blob may have no record in the object database.
    pub fn diff_id(&mut self, id: ObjectId) -> Result<String, Error> {
        self.prefix(id, self.length, true)
    }

    fn prefix(
        &mut self,
        id: ObjectId,
        requested: usize,
        allow_absent: bool,
    ) -> Result<String, Error> {
        let hex_len = id.kind().byte_len() * 2;
        let min = requested.clamp(4, hex_len);
        if min == hex_len {
            return Ok(id.to_string());
        }
        if allow_absent && id.is_null() {
            return Ok(id.to_string()[..min].to_owned());
        }
        let key = (id, min, allow_absent);
        if let Some(cached) = self.cache.get(&key) {
            return Ok(cached.clone());
        }
        let full = id.to_string();
        if let AbbrevSession::Deferred(repo) = &self.session {
            let mut session = crate::store::odb::ReadSession::new(repo.object_database()?);
            session.expect_long_walk();
            self.session = AbbrevSession::Open(Box::new(session));
        }
        let AbbrevSession::Open(session) = &mut self.session else {
            return Err(Error::Injected("missing abbreviation reader"));
        };
        let mut resolved = None;
        for len in min..full.len() {
            match session.resolve_prefix_cached(&full.as_bytes()[..len], &mut self.loose) {
                Ok(None) if allow_absent => {
                    resolved = Some(full[..len].to_owned());
                    break;
                }
                Ok(Some(found)) if found == id.oid() => {
                    resolved = Some(full[..len].to_owned());
                    break;
                }
                Ok(_) | Err(crate::store::Error::Malformed("ambiguous abbreviated object ID")) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let result = resolved.unwrap_or(full);
        self.cache.insert(key, result.clone());
        Ok(result)
    }
}

pub(crate) fn file_stat(path: Vec<u8>, old: Option<&Version>, new: Option<&Version>) -> FileStat {
    fn data(version: Option<&Version>) -> &[u8] {
        version.map_or(&[], |version| &version.data)
    }
    let (before, after) = (data(old), data(new));
    let mut stat = FileStat {
        path,
        insertions: 0,
        deletions: 0,
        binary_sizes: None,
        unchanged_binary: false,
        from: None,
    };
    if before
        .iter()
        .take(8000)
        .chain(after.iter().take(8000))
        .any(|byte| *byte == 0)
    {
        stat.binary_sizes = Some((before.len(), after.len()));
        stat.unchanged_binary = before == after;
    } else if let Some((insertions, deletions)) =
        crate::diff_options::alignment::quick_counts(before, after)
    {
        stat.insertions = insertions;
        stat.deletions = deletions;
    } else if before != after {
        for line in similar::TextDiff::from_lines(before, after).iter_all_changes() {
            match line.tag() {
                similar::ChangeTag::Insert => stat.insertions += 1,
                similar::ChangeTag::Delete => stat.deletions += 1,
                similar::ChangeTag::Equal => {}
            }
        }
    }
    stat
}

/// Validate literal path operands (`mv`); pathspec operands use
/// [`crate::pathspec::Pathspecs`].
pub(crate) fn validate_pathspecs(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path == b"." {
            continue;
        }
        if path.starts_with(b":") || path.iter().any(|byte| b"*?[".contains(byte)) {
            return Err(Error::UnsupportedCapability("glob or magic pathspec"));
        }
        crate::inspection::validate_path(path)?;
    }
    Ok(())
}

pub(crate) fn matches_path(spec: &[u8], path: &[u8]) -> bool {
    let trailing = spec.ends_with(b"/");
    let spec = spec.strip_suffix(b"/").unwrap_or(spec);
    spec == b"."
        || (!trailing && path == spec)
        || path
            .strip_prefix(spec)
            .is_some_and(|tail| tail.starts_with(b"/"))
}
