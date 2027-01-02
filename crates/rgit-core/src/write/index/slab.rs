//! Stage directly from a validated, plain v2 index. Each unchanged record is
//! already canonical. Keep paths borrowed until the new checksum is complete.
use super::*;
use rgit_kernel::index::{Version, encode_body};

pub(super) fn encode(
    view: &IndexView,
    state: &IndexState,
    changes: &BTreeMap<Vec<u8>, Change>,
    proven: &[usize],
    worktree: stat::Worktree<'_>,
) -> Result<AddImage, Error> {
    let mut cache = crate::store::index::cache_tree::Cache::read(view, state.hash);
    let fast_tree = cache
        .as_ref()
        .is_some_and(|c| c.dirs[0].cached.is_some_and(|(n, _)| n == view.len()));
    let mut output = Image::new(view);
    let mut pending = changes.iter().peekable();
    let mut position = 0;
    let mut count = 0usize;
    let mut encoded = 0;
    let mut error = None;
    let mut racy = stat::Racy::new(Some(state.modified), state.hash, Some(worktree));
    let raw = view.image();
    let mut first_dirty = view.record_offset(view.len());
    if fast_tree {
        while position < view.len() || pending.peek().is_some() {
            let cur_path = (position < view.len()).then(|| view.path(position));
            if let Some((path, change)) =
                pending.next_if(|(path, _)| cur_path.is_none_or(|cp| path.as_slice() <= cp))
            {
                let start = view.record_offset(position);
                let existing = (cur_path == Some(path.as_slice()))
                    .then(|| view.get(position))
                    .flatten();
                position += usize::from(existing.is_some());
                let width = view.record_offset(position) - start;
                let row = match change {
                    Change::Remove => {
                        first_dirty = first_dirty.min(start);
                        output.replace(start, width, &[]);
                        continue;
                    }
                    Change::RefreshStat { stat } => {
                        let Some(row) = existing else {
                            return Err(Error::Injected("stat refresh missing index row"));
                        };
                        EntryRef { stat: *stat, ..row }
                    }
                    Change::Stage { id, mode, stat, .. } => EntryRef {
                        path,
                        mode: *mode,
                        id: *id,
                        stat: *stat,
                        stage: 0,
                        assume_valid: false,
                        skip_worktree: false,
                        intent_to_add: false,
                    },
                };
                let record =
                    encode_body(&[row.to_stored().kernel_entry()], Version::V2, state.hash)?;
                first_dirty = first_dirty.min(start);
                output.replace(start, width, &record[12..]);
                encoded += 1;
                count += 1;
                continue;
            }
            // Fast raw-byte racy check: avoid decoding all stat/oid fields when
            // mtime.secs is strictly older than the index timestamp.
            let rec_off = view.record_offset(position);
            if racy.suspects_raw_mtime(raw, rec_off)
                && let Some(row) = view.get(position)
                && row.mode != crate::submodule::GITLINK
                && (proven.is_empty() || proven.binary_search(&position).is_err())
                && racy.must_smudge(row.path, &row.id, &row.stat)
            {
                first_dirty = first_dirty.min(rec_off + 36);
                output.replace(rec_off + 36, 4, &[0; 4]);
                encoded += 1;
            }
            position += 1;
            count += 1;
        }
    } else {
        let mut rows = std::iter::from_fn(|| {
            loop {
                let old = view.get(position);
                let Some((path, change)) =
                    pending.next_if(|(path, _)| old.is_none_or(|row| path.as_slice() <= row.path))
                else {
                    let row = old?;
                    // Same rule as smudge_with. Only the four-byte stat size
                    // changes. The cached tree ignores stat data.
                    if row.mode != crate::submodule::GITLINK
                        && (proven.is_empty() || proven.binary_search(&position).is_err())
                        && racy.must_smudge(row.path, &row.id, &row.stat)
                    {
                        let at = view.record_offset(position) + 36;
                        first_dirty = first_dirty.min(at);
                        output.replace(at, 4, &[0; 4]);
                        encoded += 1;
                    }
                    position += 1;
                    count += 1;
                    return Some(row);
                };
                let start = view.record_offset(position);
                let existing = old.filter(|row| row.path == path);
                position += usize::from(existing.is_some());
                let width = view.record_offset(position) - start;
                let row = match change {
                    Change::Remove => {
                        first_dirty = first_dirty.min(start);
                        output.replace(start, width, &[]);
                        continue;
                    }
                    Change::RefreshStat { stat } => {
                        let Some(row) = existing else {
                            error = Some(Error::Injected("stat refresh missing index row"));
                            return None;
                        };
                        EntryRef { stat: *stat, ..row }
                    }
                    Change::Stage { id, mode, stat, .. } => EntryRef {
                        path,
                        mode: *mode,
                        id: *id,
                        stat: *stat,
                        stage: 0,
                        assume_valid: false,
                        skip_worktree: false,
                        intent_to_add: false,
                    },
                };
                match encode_body(&[row.to_stored().kernel_entry()], Version::V2, state.hash) {
                    Ok(record) => {
                        first_dirty = first_dirty.min(start);
                        output.replace(start, width, &record[12..]);
                    }
                    Err(e) => {
                        error = Some(e.into());
                        return None;
                    }
                }
                encoded += 1;
                count += 1;
                return Some(row);
            }
        });
        if let Some(cache) = &mut cache {
            cache.bind(&mut rows);
        } else {
            rows.by_ref().for_each(drop);
        }
    }
    let tail = if let Some(mut cache) = cache {
        for (path, change) in changes {
            match change {
                Change::RefreshStat { .. } => continue,
                Change::Stage { id, mode, .. }
                    if view
                        .stage_zero(path)
                        .is_some_and(|row| row.mode == *mode && row.id == *id) =>
                {
                    continue;
                }
                _ => cache.invalidate(path),
            }
        }
        cache.extension()?
    } else {
        Vec::new()
    };
    if let Some(error) = error {
        return Err(error);
    }
    let count =
        u32::try_from(count).map_err(|_| Error::UnsupportedCapability("index entry count"))?;
    if count as usize != view.len() {
        first_dirty = 8;
    }
    crate::store::count_work(|work| work.add_encoded_rows += encoded);
    output.finish(view, state.hash, count, tail, first_dirty)
}

/// A few equal-width changes can reuse the original allocation after CAS.
/// On the first length change or a large smudge batch, switch once to a
/// contiguous output and copy each untouched span just once.
struct Image<'a> {
    original: &'a [u8],
    patches: Vec<(usize, Vec<u8>)>,
    full: Option<Vec<u8>>,
    cursor: usize,
    end: usize,
}

impl<'a> Image<'a> {
    fn new(view: &'a IndexView) -> Self {
        Self {
            original: view.image(),
            patches: Vec::new(),
            full: None,
            cursor: 0,
            end: view.record_offset(view.len()),
        }
    }

    fn replace(&mut self, start: usize, width: usize, bytes: &[u8]) {
        if self.full.is_none() && width == bytes.len() && self.patches.len() < 512 {
            self.patches.push((start, bytes.to_vec()));
            return;
        }
        let out = self.full.get_or_insert_with(|| {
            let mut out = Vec::with_capacity(self.original.len());
            out.extend_from_slice(&self.original[..start]);
            for (pos, data) in self.patches.drain(..) {
                out[pos..pos + data.len()].copy_from_slice(&data);
            }
            self.cursor = start;
            out
        });
        out.extend_from_slice(&self.original[self.cursor..start]);
        out.extend_from_slice(bytes);
        self.cursor = start + width;
    }

    fn finish(
        self,
        view: &IndexView,
        hash: crate::HashKind,
        count: u32,
        tail: Vec<u8>,
        first_dirty: usize,
    ) -> Result<AddImage, Error> {
        if let Some(mut out) = self.full {
            out[8..12].copy_from_slice(&count.to_be_bytes());
            out.extend_from_slice(&self.original[self.cursor..self.end]);
            out.extend_from_slice(&tail);
            out.extend_from_slice(view.updated_checksum_from(&out, first_dirty)?.as_slice());
            Ok(AddImage::Full(out))
        } else {
            Ok(AddImage::Edits(IndexEdits::checksummed(
                hash,
                self.original,
                self.patches,
                self.end,
                tail,
            )?))
        }
    }
}
