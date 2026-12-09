//! Read-only index/tree/worktree comparisons and byte-preserving patches.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use crate::fsx::{Anchor, Kind};
use crate::inspection::{InspectionObjects, entries};
use crate::store::attributes::Attribute;
use crate::write::{MetadataSnapshot, hash_object, read_info_metadata};
use crate::{Error, IndexEntry, ObjectId, ObjectKind, Repository};

/// A changed path and its Git name-status code (A, D, M, T, or U).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: Vec<u8>,
    pub code: u8,
}

pub(crate) struct Version {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) data: Vec<u8>,
}

impl Repository {
    /// Compare HEAD to the index (`cached`) or the index to tracked worktree files.
    /// Rename detection is disabled; conflicts are reported once with code U.
    pub fn diff_entries(&self, cached: bool) -> Result<Vec<DiffEntry>, Error> {
        Ok(self.diff(cached, false)?.0)
    }

    /// Render unified patches with three context lines. All data stays in memory;
    /// neither converted blobs nor refreshed index entries are persisted.
    pub fn diff_patch(&self, cached: bool) -> Result<Vec<u8>, Error> {
        Ok(self.diff(cached, true)?.1)
    }

    fn diff(&self, cached: bool, patch: bool) -> Result<(Vec<DiffEntry>, Vec<u8>), Error> {
        self.inspection_execution_policy()?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let index = entries(&self.read_index_anchored(&git)?);
        let head = if cached {
            self.head_entries(&git, &common)?
        } else {
            Vec::new()
        };
        let conflicts: BTreeSet<_> = index
            .iter()
            .filter(|entry| entry.stage != 0)
            .map(|entry| entry.path.clone())
            .collect();
        if patch && !conflicts.is_empty() {
            return Err(Error::UnsupportedCapability("combined conflict patches"));
        }
        let indexed: BTreeMap<_, _> = index
            .iter()
            .filter(|entry| entry.stage == 0)
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        let mut worktree_versions = BTreeMap::new();
        let changes = if cached {
            crate::status::staged_changes(&head, &index)
        } else {
            if index.iter().any(|entry| entry.mode == 0o160000) {
                return Err(Error::UnsupportedCapability("submodule worktree status"));
            }
            let anchor = self.worktree_anchor()?;
            let mut worktree =
                WorktreeRead::new(self, &anchor, &common, &index, std::iter::empty())?;
            let mut changes = Vec::new();
            for entry in indexed.values() {
                if let Some((code, version)) = worktree.change(entry)? {
                    if patch {
                        worktree_versions.insert(entry.path.as_slice(), version);
                    }
                    changes.push((entry.path.clone(), code));
                }
            }
            changes
        };
        let mut changes: Vec<_> = changes
            .into_iter()
            .chain(conflicts.into_iter().map(|path| (path, b'U')))
            .map(|(path, code)| DiffEntry { path, code })
            .collect();
        changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut output = Vec::new();
        if !patch {
            return Ok((changes, output));
        }
        let mut objects = InspectionObjects::new(self, &common)?;
        let head_by_path: BTreeMap<_, _> = head
            .iter()
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        for change in &changes {
            let path = change.path.as_slice();
            let entry = indexed.get(path).copied();
            let old = if cached {
                head_by_path.get(path).copied()
            } else {
                // Removed ITA files have the stored empty blob as their old
                // version, allowing the patch to represent the deletion.
                entry.filter(|entry| !entry.intent_to_add || change.code == b'D')
            };
            let old = old
                .map(|entry| diff_blob(&mut objects, entry))
                .transpose()?;
            let new = if cached {
                entry
                    .filter(|entry| !entry.intent_to_add)
                    .map(|entry| diff_blob(&mut objects, entry))
                    .transpose()?
            } else {
                worktree_versions.remove(path).flatten()
            };
            // A type change is two ordinary patches, which Git can apply. Combining
            // file and symlink modes into a single patch is ambiguous to consumers.
            if old
                .as_ref()
                .zip(new.as_ref())
                .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
            {
                render_patch(&mut output, &change.path, old.as_ref(), None)?;
                render_patch(&mut output, &change.path, None, new.as_ref())?;
            } else {
                render_patch(&mut output, &change.path, old.as_ref(), new.as_ref())?;
            }
        }
        Ok((changes, output))
    }
}

fn diff_blob(objects: &mut InspectionObjects, entry: &IndexEntry) -> Result<Version, Error> {
    if !matches!(entry.mode, 0o100644 | 0o100755 | 0o120000) {
        return Err(Error::UnsupportedCapability(
            "submodule or unknown-mode patches",
        ));
    }
    let (actual, data) = objects.read(entry.id)?;
    if actual != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual,
        });
    }
    Ok(Version {
        mode: entry.mode,
        id: entry.id,
        data,
    })
}

pub(crate) struct WorktreeRead<'a> {
    anchor: &'a Anchor,
    repo: &'a Repository,
    objects: InspectionObjects,
    snapshot: MetadataSnapshot,
    autocrlf: bool,
    pub(crate) ignorecase: bool,
    filemode: bool,
    symlinks: bool,
}

impl<'a> WorktreeRead<'a> {
    pub(crate) fn new(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        entries: &[IndexEntry],
        directories: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, Error> {
        let mut objects = InspectionObjects::new(repo, common)?;
        crate::write::failpoint("inspect.before-info-read")?;
        let (exclude, attributes) = read_info_metadata(common)?;
        let ignorecase = repo.config_bool("core.ignorecase")?.unwrap_or(false);
        let mut snapshot = MetadataSnapshot::new(ignorecase, exclude, attributes);
        snapshot.read_directory(anchor, b"")?;
        for entry in entries {
            crate::status::tracked_parents(anchor, &entry.path, |directory| {
                snapshot.read_directory(anchor, directory).map(drop)
            })?;
        }
        for directory in directories {
            snapshot.read_directory(anchor, directory)?;
        }
        // A missing worktree .gitattributes can be supplied by the index.
        for entry in entries.iter().filter(|entry| {
            entry.stage == 0
                && !entry.intent_to_add
                && entry.mode & 0o170000 == 0o100000
                && entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
        }) {
            if snapshot.bytes(&entry.path).is_none()
                && crate::status::tracked_parents(anchor, &entry.path, |_| Ok(()))?
            {
                let blob = diff_blob(&mut objects, entry)?;
                snapshot.insert(entry.path.clone(), blob.data);
            }
        }
        let autocrlf = repo
            .config_value("core.autocrlf")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"input"))
            || repo.config_bool("core.autocrlf")?.unwrap_or(false);
        Ok(Self {
            anchor,
            repo,
            objects,
            snapshot,
            autocrlf,
            ignorecase,
            filemode: repo.config_bool("core.filemode")?.unwrap_or(true),
            symlinks: repo.config_bool("core.symlinks")?.unwrap_or(true),
        })
    }

    pub(crate) fn is_ignored(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.snapshot.is_ignored(path, is_dir)
    }

    pub(crate) fn change(
        &mut self,
        entry: &IndexEntry,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if entry.assume_unchanged || entry.skip_worktree {
            return Ok(None);
        }
        let version = self.version(entry)?;
        let code = match &version {
            None => b'D',
            Some(_) if entry.intent_to_add => b'A',
            Some(new) if entry.mode & 0o170000 != new.mode & 0o170000 => b'T',
            Some(new) if entry.id != new.id || entry.mode != new.mode => b'M',
            _ => return Ok(None),
        };
        Ok(Some((code, version)))
    }

    fn version(&mut self, entry: &IndexEntry) -> Result<Option<Version>, Error> {
        let path = &entry.path;
        if !crate::status::tracked_parents(self.anchor, path, |_| Ok(()))? {
            return Ok(None);
        }
        let Some(meta) = self.anchor.lstat(path)? else {
            return Ok(None);
        };
        crate::write::failpoint("inspect.before-leaf-open")?;
        let changed = || Error::UnsupportedCapability("tracked path changed while opening");
        let (mode, data) = match meta.kind {
            Kind::Dir => return Ok(None),
            Kind::Symlink => {
                let target = self.anchor.read_link(path)?;
                if self.anchor.lstat(path)? != Some(meta) {
                    return Err(changed());
                }
                (0o120000, target)
            }
            Kind::File { .. } => {
                let (mut file, opened) = self.anchor.open_read(path)?;
                if opened.id != meta.id {
                    return Err(changed());
                }
                if entry.mode == 0o120000 && !self.symlinks {
                    let mut data = Vec::new();
                    file.read_to_end(&mut data)?;
                    (0o120000, data)
                } else {
                    let executable = if self.filemode {
                        opened.kind == (Kind::File { executable: true })
                    } else {
                        entry.mode == 0o100755
                    };
                    let mode = if executable { 0o100755 } else { 0o100644 };
                    (mode, self.convert(file, entry)?)
                }
            }
            Kind::Other => {
                return Err(Error::UnsupportedCapability(
                    "special tracked worktree file",
                ));
            }
        };
        let id = hash_object(self.repo.object_hash(), ObjectKind::Blob, &data)?;
        Ok(Some(Version { mode, data, id }))
    }

    fn convert(&mut self, mut file: std::fs::File, entry: &IndexEntry) -> Result<Vec<u8>, Error> {
        let attrs = self.snapshot.attributes(&entry.path)?;
        let attr = |name: &[u8]| attrs.get(name).unwrap_or(&Attribute::Unspecified);
        if matches!(attr(b"working-tree-encoding"), Attribute::Value(encoding) if !encoding.eq_ignore_ascii_case(b"utf-8") && !encoding.eq_ignore_ascii_case(b"utf8"))
        {
            return Err(Error::UnsupportedCapability(
                "working-tree-encoding conversion",
            ));
        }

        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        if attr(b"ident") == &Attribute::Set {
            data = collapse_ident(&data);
        }
        let text = match attr(b"text") {
            Attribute::Unspecified => attr(b"crlf"),
            text => text,
        };
        let explicit_eol = matches!(attr(b"eol"), Attribute::Value(eol) if matches!(eol.as_slice(), b"lf" | b"crlf"));
        let auto = match text {
            Attribute::Value(mode) => mode == b"auto",
            Attribute::Unspecified => self.autocrlf && !explicit_eol,
            _ => false,
        };
        if matches!(text, Attribute::Unset)
            || !(auto || explicit_eol || matches!(text, Attribute::Set))
            || !has_crlf(&data)
        {
            return Ok(data);
        }
        if auto
            && (!looks_like_text(&data)
                || (!entry.intent_to_add && has_index_crlf(&mut self.objects, entry)?))
        {
            return Ok(data);
        }

        let mut normalized = Vec::with_capacity(data.len());
        let mut input = data.as_slice();
        while let Some(offset) = input.iter().position(|&byte| byte == b'\r') {
            let length = offset + usize::from(input.get(offset + 1) != Some(&b'\n'));
            normalized.extend_from_slice(&input[..length]);
            input = &input[offset + 1..];
        }
        normalized.extend_from_slice(input);
        Ok(normalized)
    }
}

fn has_crlf(data: &[u8]) -> bool {
    data.windows(2).any(|pair| pair == b"\r\n")
}

fn has_index_crlf(objects: &mut InspectionObjects, entry: &IndexEntry) -> Result<bool, Error> {
    Ok(entry.mode != 0o120000 && has_crlf(&diff_blob(objects, entry)?.data))
}

fn looks_like_text(data: &[u8]) -> bool {
    let mut printable = 0usize;
    let mut nonprintable = 0usize;
    for (index, &byte) in data.iter().enumerate() {
        match byte {
            0 => return false,
            b'\r' if data.get(index + 1) != Some(&b'\n') => return false,
            b'\r' | b'\n' => {}
            8 | 9 | 12 | 27 | 32..=126 | 128..=255 => printable += 1,
            26 if index + 1 == data.len() => {}
            _ => nonprintable += 1,
        }
    }
    (printable >> 7) >= nonprintable
}

fn collapse_ident(data: &[u8]) -> Vec<u8> {
    use bstr::ByteSlice;
    let mut output = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(start) = rest.find(b"$Id:") {
        output.extend_from_slice(&rest[..start]);
        let value = &rest[start + 4..];
        match value.iter().position(|&byte| matches!(byte, b'$' | b'\n')) {
            Some(end) if value[end] == b'$' => {
                output.extend_from_slice(b"$Id$");
                rest = &value[end + 1..];
            }
            Some(end) => {
                output.extend_from_slice(&rest[start..start + 5 + end]);
                rest = &value[end + 1..];
            }
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    output.extend_from_slice(rest);
    output
}

fn patch_path(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let bytes: Vec<_> = prefix.iter().chain(path).copied().collect();
    if bytes
        .iter()
        .all(|byte| (33..127).contains(byte) && ![b'"', b'\\'].contains(byte))
    {
        return bytes;
    }
    let mut quoted = vec![b'"'];
    for byte in bytes {
        match byte {
            b'"' | b'\\' => {
                quoted.push(b'\\');
                quoted.push(byte);
            }
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b'\r' => quoted.extend_from_slice(b"\\r"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            32..=126 => quoted.push(byte),
            _ => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

pub(crate) fn render_patch(
    output: &mut Vec<u8>,
    path: &[u8],
    old: Option<&Version>,
    new: Option<&Version>,
) -> Result<(), Error> {
    if old.is_none() && new.is_none() {
        return Ok(());
    }
    if old
        .zip(new)
        .is_some_and(|(a, b)| a.mode == b.mode && a.data == b.data)
    {
        return Ok(());
    }
    let a = patch_path(b"a/", path);
    let b = patch_path(b"b/", path);
    output.extend_from_slice(b"diff --git ");
    output.extend_from_slice(&a);
    output.push(b' ');
    output.extend_from_slice(&b);
    output.push(b'\n');
    match (old, new) {
        (None, Some(new)) => writeln!(output, "new file mode {:06o}", new.mode)?,
        (Some(old), None) => writeln!(output, "deleted file mode {:06o}", old.mode)?,
        (Some(old), Some(new)) if old.mode != new.mode => {
            writeln!(
                output,
                "old mode {:06o}\nnew mode {:06o}",
                old.mode, new.mode
            )?;
        }
        _ => {}
    }
    let hash = old
        .or(new)
        .ok_or(Error::UnsupportedCapability("empty diff version"))?
        .id
        .kind();
    let old_id = old.map_or(ObjectId::null(hash), |version| version.id);
    let new_id = new.map_or(ObjectId::null(hash), |version| version.id);
    write!(output, "index {old_id}..{new_id}")?;
    if let Some((old, _)) = old.zip(new).filter(|(old, new)| old.mode == new.mode) {
        write!(output, " {:06o}", old.mode)?;
    }
    output.push(b'\n');
    let old_data = old.map_or(&[][..], |version| version.data.as_slice());
    let new_data = new.map_or(&[][..], |version| version.data.as_slice());
    if old_data == new_data {
        return Ok(());
    }
    let old_label = if old.is_some() {
        a.as_slice()
    } else {
        b"/dev/null"
    };
    let new_label = if new.is_some() {
        b.as_slice()
    } else {
        b"/dev/null"
    };
    if old_data
        .iter()
        .take(8000)
        .chain(new_data.iter().take(8000))
        .any(|byte| *byte == 0)
    {
        output.extend_from_slice(b"Binary files ");
        output.extend_from_slice(old_label);
        output.extend_from_slice(b" and ");
        output.extend_from_slice(new_label);
        output.extend_from_slice(b" differ\n");
        return Ok(());
    }
    output.extend_from_slice(b"--- ");
    output.extend_from_slice(old_label);
    output.extend_from_slice(b"\n+++ ");
    output.extend_from_slice(new_label);
    output.push(b'\n');
    let diff = similar::TextDiff::from_lines(old_data, new_data);
    // UnifiedDiff::to_writer uses Display for each hunk in similar 2.7, which
    // replaces invalid UTF-8. Hunk::to_writer writes the original byte slices.
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        hunk.to_writer(&mut *output)?;
    }
    Ok(())
}
