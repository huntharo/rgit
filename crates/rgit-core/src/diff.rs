//! Read-only index/tree/worktree comparisons and byte-preserving patches.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use gix::attrs::{Search, search::MetadataCollection};
use gix::filter::plumbing as filter;
use gix::index::entry::Mode;

use crate::fsx::{Anchor, Kind};
use crate::inspection::{InspectionObjects, entries};
use crate::write::{MetadataSnapshot, hash_object, read_info_metadata};
use crate::{BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository};

/// A changed path and its Git name-status code (A, D, M, T, or U).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: Vec<u8>,
    pub code: u8,
}

pub(crate) struct Version {
    mode: u32,
    id: ObjectId,
    data: Vec<u8>,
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
        let index = entries(&*self.read_index_anchored(&git)?);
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

fn diff_blob(objects: &mut InspectionObjects<'_>, entry: &IndexEntry) -> Result<Version, Error> {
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
    objects: InspectionObjects<'a>,
    snapshot: MetadataSnapshot,
    stack: gix::worktree::Stack,
    pipeline: filter::Pipeline,
    info_attributes: Option<Vec<u8>>,
    attribute_rules: Option<AttributeRules>,
    pub(crate) ignorecase: bool,
    filemode: bool,
    symlinks: bool,
}

struct AttributeRules {
    parent: Vec<u8>,
    search: Search,
    collection: MetadataCollection,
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
        let hash = repo.inner.object_hash();
        let mut snapshot = MetadataSnapshot::new(hash);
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
                snapshot.insert(entry.path.clone(), blob.data)?;
            }
        }
        let config = repo.inner.config_snapshot();
        let config = config.plumbing();
        let ignorecase = config.boolean("core.ignorecase")?.unwrap_or(false);
        let precious = config.boolean("gitoxide.parsePrecious")?.unwrap_or(false);
        let stack = snapshot.stack(
            anchor.display_path(),
            ignorecase,
            exclude.as_deref(),
            precious,
        )?;
        let mut options = gix::filter::Pipeline::options(&repo.inner)?;
        options.drivers.clear();
        let pipeline = filter::Pipeline::new(Default::default(), hash, options);
        Ok(Self {
            anchor,
            repo,
            objects,
            snapshot,
            stack,
            pipeline,
            info_attributes: attributes,
            attribute_rules: None,
            ignorecase,
            filemode: config.boolean("core.filemode")?.unwrap_or(true),
            symlinks: config.boolean("core.symlinks")?.unwrap_or(true),
        })
    }

    pub(crate) fn is_ignored(&mut self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.snapshot.check(path, false)?;
        let mode = if is_dir { Mode::DIR } else { Mode::FILE };
        Ok(self
            .stack
            .at_entry(BStr::new(path), Some(mode), &self.snapshot)?
            .is_excluded())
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
        let id = hash_object(self.repo.inner.object_hash(), ObjectKind::Blob, &data)?;
        Ok(Some(Version { mode, data, id }))
    }

    fn convert(&mut self, file: std::fs::File, entry: &IndexEntry) -> Result<Vec<u8>, Error> {
        self.snapshot.check(&entry.path, false)?;
        let relative = BStr::new(&entry.path);
        if let Some(info) = self.info_attributes.as_deref() {
            let parent = entry
                .path
                .iter()
                .rposition(|&byte| byte == b'/')
                .map_or(&[][..], |offset| &entry.path[..offset]);
            if self
                .attribute_rules
                .as_ref()
                .is_none_or(|rules| rules.parent != parent)
            {
                self.attribute_rules = Some(self.attribute_rules_for(parent, info)?);
            }
        }
        let platform = self.stack.at_entry(relative, None, &self.snapshot)?;
        let mut attributes = |path: &BStr, out: &mut gix::attrs::search::Outcome| {
            if let Some(rules) = &self.attribute_rules {
                let case = if self.ignorecase {
                    gix::glob::pattern::Case::Fold
                } else {
                    gix::glob::pattern::Case::Sensitive
                };
                out.initialize(&rules.collection);
                rules
                    .search
                    .pattern_matching_relative_path(path, case, None, out);
            } else {
                platform.matching_attributes(out);
            }
        };
        let mut index_object = |out: &mut Vec<u8>| {
            let blob = diff_blob(&mut self.objects, entry).map_err(gix::Error::from_error)?;
            *out = blob.data;
            Ok(Some(()))
        };
        let mut bytes = Vec::new();
        self.pipeline
            .convert_to_git(
                file,
                gix::path::from_bstr(relative)?.as_ref(),
                &mut attributes,
                &mut index_object,
            )?
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    // The info file has precedence over every per-directory attributes
    // file. The normal stack takes it by pathname, so build these rules from
    // the same anchored snapshots when the higher-priority file exists.
    fn attribute_rules_for(&self, parent: &[u8], info: &[u8]) -> Result<AttributeRules, Error> {
        let mut search = Search::default();
        let mut collection = MetadataCollection::default();
        let dirs = std::iter::once(&parent[..0])
            .chain(
                parent
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &byte)| (byte == b'/').then_some(&parent[..i])),
            )
            .chain((!parent.is_empty()).then_some(parent));
        let root = self.anchor.display_path();
        for directory in dirs {
            let path = crate::status::join(directory, b".gitattributes");
            if let Some(data) = self.snapshot.bytes(&path) {
                let label = root.join(gix::path::from_bstr(BStr::new(&path))?);
                search.add_patterns_buffer(
                    data,
                    label,
                    Some(root),
                    &mut collection,
                    directory.is_empty(),
                )?;
            }
        }
        search.add_patterns_buffer(
            info,
            root.join("info-attributes"),
            Some(root),
            &mut collection,
            true,
        )?;
        Ok(AttributeRules {
            parent: parent.to_vec(),
            search,
            collection,
        })
    }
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

fn render_patch(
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
