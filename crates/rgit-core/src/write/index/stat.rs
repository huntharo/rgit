//! Stat fields of an already encoded index image, and the racy-git rule.
use super::*;
use std::time::SystemTime;

use crate::store::HashKind;
use crate::store::index::Decoded;

/// The stat words before the mode, the mode, and the words after it.
const HEAD: usize = 24;
const TAIL: usize = 28;
const END: usize = 40;

fn view(bytes: &[u8], hash: HashKind) -> Option<IndexView> {
    match IndexView::decode_unchecked(bytes.to_vec(), hash, std::time::UNIX_EPOCH) {
        Ok(Decoded::View(view)) => Some(view),
        // Split and sparse images store some rows elsewhere. Their stat data
        // stays conservative, which only costs a later content comparison.
        Ok(Decoded::Sparse(_)) | Err(_) => None,
    }
}

/// A cache-only refresh or fixed-width patch advances the index timestamp.
/// Clear sizes of suspect retained rows before checksumming the new image.
pub(in crate::write) fn smudge_view(
    view: &IndexView,
    hash: HashKind,
    image: &mut [u8],
) -> Option<usize> {
    let racy = Racy::new(Some(view.modified()), hash, None);
    let mut first_dirty = None;
    for (i, row) in view.iter().enumerate() {
        if row.mode != 0o160000 && racy.suspects(&row.stat) {
            let size = view.record_offset(i) + 36;
            if image[size..size + 4] != [0; 4] {
                image[size..size + 4].fill(0);
                first_dirty.get_or_insert(size);
            }
        }
    }
    first_dirty
}

/// Overwrite the 36-byte stat fields (preserving mode at bytes 24..28) at
/// `start` inside an encoded index buffer.
pub(in crate::write) fn write_stat_at(
    image: &mut [u8],
    start: usize,
    new: Stat,
) -> Result<(), Error> {
    let record = image
        .get_mut(start..start + END)
        .ok_or(Error::Injected("index record out of range"))?;
    for (at, word) in [
        (0, new.ctime.secs),
        (4, new.ctime.nsecs),
        (8, new.mtime.secs),
        (12, new.mtime.nsecs),
        (16, new.dev),
        (20, new.ino),
        (TAIL, new.uid),
        (TAIL + 4, new.gid),
        (TAIL + 8, new.size),
    ] {
        record[at..at + 4].copy_from_slice(&word.to_be_bytes());
    }
    Ok(())
}

/// Replace the stat fields of selected rows in place. Every other byte,
/// including all extensions, is preserved: none of them covers stat data.
/// Returns `None` when nothing changes or the layout is not supported.
pub(in crate::write) fn patch(
    bytes: &[u8],
    hash: HashKind,
    mut stat: impl FnMut(&EntryRef<'_>) -> Option<Stat>,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(view) = view(bytes, hash) else {
        return Ok(None);
    };
    let mut out: Option<Vec<u8>> = None;
    for position in 0..view.len() {
        let Some(row) = view.get(position) else {
            continue;
        };
        let Some(new) = stat(&row).filter(|new| *new != row.stat) else {
            continue;
        };
        let start = view.record_offset(position);
        let record = out
            .get_or_insert_with(|| bytes.to_vec())
            .get_mut(start..start + END)
            .ok_or(Error::Injected("index record out of range"))?;
        for (at, word) in [
            (0, new.ctime.secs),
            (4, new.ctime.nsecs),
            (8, new.mtime.secs),
            (12, new.mtime.nsecs),
            (16, new.dev),
            (20, new.ino),
            (TAIL, new.uid),
            (TAIL + 4, new.gid),
            (TAIL + 8, new.size),
        ] {
            record[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    }
    let Some(mut out) = out else {
        return Ok(None);
    };
    let body = out.len() - hash.byte_len();
    // Keep the all-zero marker of an index written without a checksum.
    if out[body..].iter().any(|&byte| byte != 0) {
        let digest = crate::inspection::hash_bytes(hash, &out[..body])?;
        out[body..].copy_from_slice(digest.as_slice());
    }
    Ok(Some(out))
}

/// Whether two images differ at most in stat fields (never the mode) and in
/// the checksum over them. Checkout recovery uses this to recognize its own
/// published index, whose rows gained the stat data of the installed files.
pub(in crate::write) fn same_except_stats(a: &[u8], b: &[u8], hash: HashKind) -> bool {
    if a == b {
        return true;
    }
    if a.len() != b.len()
        || crate::store::index::verify_checksum(a, hash).is_err()
        || crate::store::index::verify_checksum(b, hash).is_err()
    {
        return false;
    }
    let (Some(left), Some(right)) = (view(a, hash), view(b, hash)) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    let mut cursor = 0;
    for position in 0..left.len() {
        let start = left.record_offset(position);
        if start != right.record_offset(position)
            || a.get(cursor..start) != b.get(cursor..start)
            || a.get(start + HEAD..start + TAIL) != b.get(start + HEAD..start + TAIL)
        {
            return false;
        }
        cursor = start + END;
    }
    let body = a.len() - hash.byte_len();
    a.get(cursor..body) == b.get(cursor..body)
}

fn whole_seconds(stat: &Stat) -> Stat {
    let mut stat = *stat;
    stat.mtime.nsecs = 0;
    stat.ctime.nsecs = 0;
    stat
}

/// The index mode of a file on disk, if Git tracks its kind.
fn tracked_mode(meta: &Meta) -> Option<u32> {
    match meta.kind {
        Kind::File { executable: true } => Some(0o100755),
        Kind::File { executable: false } => Some(0o100644),
        Kind::Symlink => Some(0o120000),
        Kind::Dir | Kind::Other => None,
    }
}

/// The files, and the repository whose attributes say how they convert.
pub(in crate::write) type Worktree<'a> = (&'a Anchor, &'a crate::store::Repository);

/// Racy-git check for rows carried from an older index into a newer one.
///
/// A row modified in the same second as (or after) the old index was written
/// may hide a later edit from a reader that compares whole seconds. Once the
/// index file is newer nothing would mark the row as suspect. C Git compares
/// such files again and clears the recorded size only if they really differ.
/// So does this, reading content only when timestamps cannot decide.
pub(in crate::write) struct Racy<'a> {
    index: Option<(i64, u32)>,
    hash: HashKind,
    worktree: Option<Worktree<'a>>,
    // Darwin resolves a whole path without symlinks in one call, for less
    // than opening its directory.
    #[cfg(all(unix, not(target_os = "macos")))]
    parents: Option<RacyDirs<'a>>,
}

#[cfg(all(unix, not(target_os = "macos")))]
enum RacyDirs<'a> {
    Fast(crate::status::DirCache<'a>),
    Strict(crate::fsx::DirCache<'a>),
}

#[cfg(all(unix, not(target_os = "macos")))]
impl RacyDirs<'_> {
    fn lstat(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        match self {
            Self::Fast(cache) => cache.lstat(path),
            Self::Strict(cache) => cache.lstat(path),
        }
    }
}

impl<'a> Racy<'a> {
    /// `modified` is the old index's mtime, `None` if there was no index.
    pub(in crate::write) fn new(
        modified: Option<SystemTime>,
        hash: HashKind,
        worktree: Option<Worktree<'a>>,
    ) -> Self {
        let index = modified.map(|time| match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(since) => (since.as_secs() as i64, since.subsec_nanos()),
            Err(error) => {
                let before = error.duration();
                let nanos = before.subsec_nanos();
                (
                    -(before.as_secs() as i64) - i64::from(nanos != 0),
                    if nanos == 0 { 0 } else { 1_000_000_000 - nanos },
                )
            }
        });
        Self {
            index,
            hash,
            worktree,
            #[cfg(all(unix, not(target_os = "macos")))]
            parents: worktree.map(|(wt, _)| {
                if crate::write::object::failpoint_active() {
                    RacyDirs::Strict(crate::fsx::DirCache::new(wt))
                } else {
                    RacyDirs::Fast(crate::status::DirCache::new(wt))
                }
            }),
        }
    }

    /// Whether a row too recent for a plain stat comparison still describes
    /// its file. Racy rows are settled by content.
    pub(in crate::write) fn proven(&mut self, row: &EntryRef<'_>) -> bool {
        let Some(index) = self.index else {
            return false;
        };
        matches!(self.lstat(row.path), Ok(Some(meta)) if tracked_mode(&meta) == Some(row.mode))
            && row.stage == 0
            && !row.intent_to_add
            && row.stat.size != 0
            && self
                .unchanged(index, row.path, &row.id, &row.stat)
                .unwrap_or(false)
    }

    /// Whether a row's stat data is missing or out of date while its file
    /// may still hold the indexed content.
    pub(in crate::write) fn outdated(&mut self, path: &[u8], mode: u32, stat: &Stat) -> bool {
        let Ok(Some(meta)) = self.lstat(path) else {
            return false;
        };
        let live = stat_of_meta(&meta);
        // A recorded size is the size of unmodified content.
        whole_seconds(&live) != whole_seconds(stat)
            && (stat.size == 0 || stat.size == live.size)
            && tracked_mode(&meta) == Some(mode)
    }

    /// Raw-byte fast path for `suspects(stat) || outdated(path, mode, stat)`,
    /// avoiding `EntryRef` / `ObjectId` decoding for the 99.9%+ clean rows.
    pub(in crate::write) fn suspects_or_outdated_raw(
        &mut self,
        path: &[u8],
        raw: &[u8],
        offset: usize,
    ) -> bool {
        if self.suspects_raw_mtime(raw, offset) {
            return true;
        }
        let Some(rec) = raw.get(offset..offset + 40) else {
            return true;
        };
        let Ok(Some(meta)) = self.lstat(path) else {
            return false;
        };
        let live = stat_of_meta(&meta);
        let ctime_secs = u32::from_be_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let mtime_secs = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]);
        let dev = u32::from_be_bytes([rec[16], rec[17], rec[18], rec[19]]);
        let ino = u32::from_be_bytes([rec[20], rec[21], rec[22], rec[23]]);
        let mode = u32::from_be_bytes([rec[24], rec[25], rec[26], rec[27]]);
        let uid = u32::from_be_bytes([rec[28], rec[29], rec[30], rec[31]]);
        let gid = u32::from_be_bytes([rec[32], rec[33], rec[34], rec[35]]);
        let size = u32::from_be_bytes([rec[36], rec[37], rec[38], rec[39]]);
        let same_whole = live.ctime.secs == ctime_secs
            && live.mtime.secs == mtime_secs
            && live.dev == dev
            && live.ino == ino
            && live.uid == uid
            && live.gid == gid
            && live.size == size;
        !same_whole && (size == 0 || size == live.size) && tracked_mode(&meta) == Some(mode)
    }

    /// Live stat data for a row whose own is missing or out of date, if the
    /// file still holds the indexed content.
    pub(in crate::write) fn refreshed(
        &mut self,
        path: &[u8],
        id: &ObjectId,
        mode: u32,
        stat: &Stat,
    ) -> Result<Option<Stat>, Error> {
        if !self.outdated(path, mode, stat) {
            return Ok(None);
        }
        let Some(meta) = self.lstat(path)? else {
            return Ok(None);
        };
        // An edit after this `lstat` changes the stat data again.
        Ok(
            (tracked_mode(&meta) == Some(mode) && self.holds(path, id, &meta)?)
                .then(|| stat_of_meta(&meta)),
        )
    }

    /// Whether the row is racy, before looking at its file.
    pub(in crate::write) fn suspects(&self, stat: &Stat) -> bool {
        self.index
            .is_some_and(|index| i64::from(stat.mtime.secs) >= index.0 && stat.size != 0)
    }

    /// Raw-byte equivalent of [`Self::suspects`] for a v2/v3 record at `offset`,
    /// avoiding full stat/oid decoding for settled entries.
    #[inline]
    pub(in crate::write) fn suspects_raw_mtime(&self, raw: &[u8], offset: usize) -> bool {
        let Some((index_secs, _)) = self.index else {
            return false;
        };
        let Some(rec) = raw.get(offset..offset + 40) else {
            return true;
        };
        let mtime_secs = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]);
        let size = u32::from_be_bytes([rec[36], rec[37], rec[38], rec[39]]);
        i64::from(mtime_secs) >= index_secs && size != 0
    }

    /// Whether the recorded size must be cleared to force a comparison.
    pub(in crate::write) fn must_smudge(
        &mut self,
        path: &[u8],
        id: &ObjectId,
        stat: &Stat,
    ) -> bool {
        let Some(index) = self.index else {
            return false;
        };
        self.suspects(stat)
            // An unreadable or missing file is not proven unchanged.
            && !self.unchanged(index, path, id, stat).unwrap_or(false)
    }

    fn lstat(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(parents) = &mut self.parents {
            return parents.lstat(path);
        }
        self.worktree.map_or(Ok(None), |(wt, _)| wt.lstat(path))
    }

    /// Compare a file whose attributes convert it on the way in. Filters
    /// need an external program, so they stay suspect.
    fn converts_to(
        &self,
        wt: &Anchor,
        store: &crate::store::Repository,
        path: &[u8],
        size: usize,
        id: &ObjectId,
    ) -> Result<bool, Error> {
        let attributes = store.attributes(path)?;
        if attributes.contains_key(b"filter".as_slice()) {
            return Ok(false);
        }
        let rule = Conversion::new(ConversionConfig::read(store)?, &attributes)?;
        if !rule.active() && rule.plain_lf() {
            return Ok(false);
        }
        let mut data = Vec::new();
        let limit = size as u64;
        if !crate::fsx::read_regular_into_bounded(
            &mut wt.open_read(path)?.0,
            limit,
            limit,
            &mut data,
        )? || data.len() != size
        {
            return Ok(false);
        }
        // Only a blob without CRLF can have the normalized ID, so assuming
        // that the indexed blob has none cannot produce a false match.
        let blob = rule.clean_tracked(data, false, || Ok(false))?;
        Ok(crate::write::hash_object(self.hash, ObjectKind::Blob, &blob)? == *id)
    }

    fn unchanged(
        &mut self,
        index: (i64, u32),
        path: &[u8],
        id: &ObjectId,
        stat: &Stat,
    ) -> Result<bool, Error> {
        let Some(meta) = self.lstat(path)? else {
            return Ok(false);
        };
        let live = stat_of_meta(&meta);
        // C Git usually compares whole seconds, so it leaves such a row alone
        // after a same-second rewrite. Only content can settle that.
        if whole_seconds(&live) != whole_seconds(stat) {
            return Ok(false);
        }
        // Both clocks have subsecond precision and the file is strictly
        // older: any edit after the index was written has a later mtime.
        if live == *stat
            && stat.mtime.nsecs != 0
            && index.1 != 0
            && meta.mtime < index
            && self.stat_is_evidence(path, &meta)
        {
            return Ok(true);
        }
        self.holds(path, id, &meta)
    }

    /// ADR-0010: a live writable mapping on APFS changes bytes but no stat
    /// field, and withholds the write generation. Without one, compare content.
    fn stat_is_evidence(&self, path: &[u8], meta: &Meta) -> bool {
        #[cfg(target_os = "macos")]
        if matches!(meta.kind, Kind::File { .. }) {
            return self.worktree.is_some_and(|(wt, _)| {
                wt.open_read(path).is_ok_and(|(file, opened)| {
                    opened == *meta
                        && crate::status::apfs::BeforeRead::sample(&file, opened).is_some()
                })
            });
        }
        let _ = (path, meta);
        true
    }

    /// Whether the file seen as `meta` has the content of blob `id`.
    fn holds(&mut self, path: &[u8], id: &ObjectId, meta: &Meta) -> Result<bool, Error> {
        let Some((wt, store)) = self.worktree else {
            return Ok(false);
        };
        let matches = match meta.kind {
            Kind::File { .. } => {
                let (file, opened) = wt.open_read(path)?;
                let size = usize::try_from(meta.len)
                    .map_err(|_| Error::UnsupportedCapability("file size"))?;
                opened == *meta
                    && (crate::write::switch::hash_file(file, self.hash, size)? == Some(id.oid())
                        || self.converts_to(wt, store, path, size, id)?)
            }
            Kind::Symlink => {
                let link = wt.read_link(path)?;
                crate::write::hash_object(self.hash, ObjectKind::Blob, &link)? == *id
            }
            Kind::Dir | Kind::Other => false,
        };
        Ok(matches && self.lstat(path)?.as_ref() == Some(meta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(version: u8, extension: &[u8]) -> Result<Vec<u8>, Error> {
        let oid = ObjectId::Sha1([7; 20]).oid();
        let row = |path, mode| {
            let mut stat = [0; 10];
            stat[6] = mode;
            rgit_kernel::index::Entry {
                stat,
                oid,
                stage: 0,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
                path,
            }
        };
        let rows = [
            row(b"dir/a".as_slice(), 0o100644),
            row(b"dir/b", 0o120000),
            row(b"z", 0o100755),
        ];
        let mut out = crate::write::switch::encode_index_body(HashKind::Sha1, version, &rows, &[])?;
        out.extend_from_slice(extension);
        out.extend_from_slice(crate::inspection::hash_bytes(HashKind::Sha1, &out)?.as_slice());
        Ok(out)
    }

    fn sample(seed: u32) -> Stat {
        Stat {
            ctime: Time {
                secs: seed,
                nsecs: seed + 1,
            },
            mtime: Time {
                secs: seed + 2,
                nsecs: seed + 3,
            },
            dev: seed + 4,
            ino: seed + 5,
            uid: seed + 6,
            gid: seed + 7,
            size: seed + 8,
        }
    }

    #[test]
    fn patches_only_stat_words_and_keeps_extensions() -> Result<(), Error> {
        // An optional extension this module knows nothing about.
        let extension = [b"XTRA".as_slice(), &4u32.to_be_bytes(), b"data"].concat();
        for version in [2, 4] {
            for extension in [&[][..], &extension] {
                let before = image(version, extension)?;
                let after = patch(&before, HashKind::Sha1, |row| {
                    (row.path != b"dir/a").then(|| sample(row.path.len() as u32 * 100))
                })?
                .ok_or(Error::Injected("nothing patched"))?;
                crate::store::index::verify_checksum(&after, HashKind::Sha1)?;
                assert!(same_except_stats(&before, &after, HashKind::Sha1));
                let view = view(&after, HashKind::Sha1).ok_or(Error::Injected("view"))?;
                let rows: Vec<_> = (0..view.len()).filter_map(|i| view.get(i)).collect();
                assert_eq!(rows[0].stat, Stat::default());
                assert_eq!((rows[1].stat, rows[1].mode), (sample(500), 0o120000));
                assert_eq!((rows[2].stat, rows[2].mode), (sample(100), 0o100755));
                let body = after.len() - 20;
                assert!(after[..body].ends_with(extension));
            }
        }
        Ok(())
    }

    #[test]
    fn recovery_comparison_rejects_every_other_difference() -> Result<(), Error> {
        let base = image(2, b"")?;
        let digest = |mut bytes: Vec<u8>| -> Result<Vec<u8>, Error> {
            let body = bytes.len() - 20;
            let sum = crate::inspection::hash_bytes(HashKind::Sha1, &bytes[..body])?;
            bytes[body..].copy_from_slice(sum.as_slice());
            Ok(bytes)
        };
        // Flip each byte of the first record in turn, with a valid checksum.
        for at in 12..12 + 72 {
            let mut changed = base.clone();
            changed[at] ^= 1;
            let changed = digest(changed)?;
            let offset = at - 12;
            let is_stat = offset < HEAD || (TAIL..END).contains(&offset);
            assert_eq!(
                same_except_stats(&base, &changed, HashKind::Sha1),
                is_stat,
                "record byte {offset}"
            );
        }
        // Damage without a matching checksum is never accepted.
        let mut torn = base.clone();
        torn[12] ^= 1;
        assert!(!same_except_stats(&base, &torn, HashKind::Sha1));
        assert!(!same_except_stats(
            &base,
            &base[..base.len() - 1],
            HashKind::Sha1
        ));
        Ok(())
    }

    #[test]
    fn racy_rows_keep_their_stat_only_when_proven_unchanged() -> Result<(), Error> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join("f"), b"same")?;
        let repo = crate::write::init(tmp.path(), &Default::default())?;
        let wt = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
        let meta = wt.lstat(b"f")?.ok_or(Error::Injected("file"))?;
        let stat = stat_of_meta(&meta);
        let id = crate::write::hash_object(HashKind::Sha1, ObjectKind::Blob, b"same")?;
        let other = crate::write::hash_object(HashKind::Sha1, ObjectKind::Blob, b"diff")?;
        let mtime = std::fs::metadata(tmp.path().join("f"))?.modified()?;
        // Windows clocks tick every 100 ns; a smaller step rounds to nothing.
        let later = mtime + std::time::Duration::from_nanos(100);
        assert!(later > mtime);
        let check = |index, id: &ObjectId, stat: &Stat| {
            Racy::new(index, HashKind::Sha1, Some((&wt, &repo.inner))).must_smudge(b"f", id, stat)
        };
        // An index from an earlier second still leaves the row racy, and only
        // the content decides when the clock does not.
        assert!(!check(Some(mtime), &id, &stat));
        assert!(check(Some(mtime), &other, &stat));
        assert!(!check(None, &other, &stat));
        if stat.mtime.nsecs != 0
            && later
                .duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|d| d.subsec_nanos() != 0 && d.as_secs() == u64::from(stat.mtime.secs))
        {
            assert!(!check(Some(later), &other, &stat));
        }
        // After a rewrite within the same second only content counts.
        let mut stale = stat;
        stale.mtime.nsecs ^= 1;
        assert!(check(Some(later), &other, &stale));
        assert!(!check(Some(later), &id, &stale));
        stale.size += 1;
        assert!(check(Some(later), &id, &stale));
        Ok(())
    }
}
