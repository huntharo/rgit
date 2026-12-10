//! Object plumbing for scripts and interchange commands.

use std::collections::BTreeSet;

use bstr::ByteSlice;
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

use crate::{
    BStr, Error, ObjectId, ObjectKind, Reference, Repository,
    inspection::{
        InspectionObjects, decode_tree, encode_tree, object_link, store_corrupt, tree_mode,
    },
    log_show::Commit,
    store::{self, HashKind},
};

pub fn parse_kind(kind: &[u8]) -> Result<ObjectKind, Error> {
    match kind {
        b"blob" => Ok(ObjectKind::Blob),
        b"tree" => Ok(ObjectKind::Tree),
        b"commit" => Ok(ObjectKind::Commit),
        b"tag" => Ok(ObjectKind::Tag),
        _ => Err(Error::UnsupportedCapability("unknown object type")),
    }
}

pub fn hash_input(
    repo: Option<&Repository>,
    kind: ObjectKind,
    data: &[u8],
    write: bool,
) -> Result<ObjectId, Error> {
    let hash = repo.map_or(HashKind::Sha1, Repository::object_hash);
    match kind {
        ObjectKind::Blob => {}
        ObjectKind::Tree => {
            decode_tree(data, hash)?;
        }
        ObjectKind::Commit => {
            Commit::parse(data, hash)?;
        }
        ObjectKind::Tag => {
            object_link(data, b"object ", hash)?;
            let _ = parse_kind(
                data.lines()
                    .nth(1)
                    .and_then(|line| line.strip_prefix(b"type "))
                    .ok_or_else(|| store_corrupt("Missing tag target type"))?,
            )?;
            if !data
                .lines()
                .nth(2)
                .is_some_and(|line| line.starts_with(b"tag "))
            {
                return Err(store_corrupt("Missing tag name"));
            }
        }
    }
    if write {
        repo.ok_or(Error::UnsupportedCapability(
            "object writes require a repository",
        ))?
        .write_loose_object(kind, data)
    } else {
        crate::write::hash_object(hash, kind, data)
    }
}

pub struct ObjectReader<'a> {
    repo: &'a Repository,
    objects: InspectionObjects,
}

pub struct Object {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl<'a> ObjectReader<'a> {
    pub fn new(repo: &'a Repository) -> Result<Self, Error> {
        Ok(Self {
            repo,
            objects: InspectionObjects::new(repo, &repo.common_anchor()?)?,
        })
    }

    /// Batch already-known full object names. Revision expressions can be
    /// resolved individually without driving a second graph walk here.
    pub fn prefetch_exact<'b>(
        &mut self,
        names: impl IntoIterator<Item = &'b [u8]>,
    ) -> Result<(), Error> {
        let width = self.repo.object_hash().byte_len() * 2;
        self.objects.prefetch(
            names
                .into_iter()
                .filter(|name| name.len() == width && name.iter().all(u8::is_ascii_hexdigit))
                .filter_map(|name| ObjectId::from_hex(&name.to_ascii_lowercase()).ok())
                .filter(|id| !id.is_null()),
        )
    }

    pub fn get(&mut self, revision: &BStr) -> Result<Option<Object>, Error> {
        let id = match self.repo.resolve(revision) {
            Ok(id) => id,
            Err(Error::MissingObject(_)) => return Ok(None),
            Err(Error::Store(error))
                if matches!(
                    error.as_ref(),
                    store::Error::MissingRef(_)
                        | store::Error::InvalidRef(_)
                        | store::Error::Malformed("Path is absent from the tree")
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match self.by_id(id) {
            Ok(object) => Ok(Some(object)),
            Err(Error::MissingObject(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Bytes the stored object occupies: a loose file's length or a packed
    /// record's length. `None` when the object is absent.
    pub fn disk_size(&mut self, id: ObjectId) -> Result<Option<u64>, Error> {
        self.objects.disk_size(id)
    }

    pub fn by_id(&mut self, id: ObjectId) -> Result<Object, Error> {
        let (kind, data) = self.objects.read(id)?;
        Ok(Object { id, kind, data })
    }
}

pub struct TreeRow<'a> {
    pub mode: u32,
    pub kind: ObjectKind,
    pub id: ObjectId,
    pub name: &'a [u8],
}

impl Object {
    pub fn tree_rows(&self) -> Result<Vec<TreeRow<'_>>, Error> {
        decode_tree(&self.data, self.id.kind()).map(|entries| {
            entries
                .into_iter()
                .map(|entry| {
                    let mode = match entry.mode {
                        TreeMode::Tree => 0o40000,
                        TreeMode::File => 0o100644,
                        TreeMode::Executable => 0o100755,
                        TreeMode::Symlink => 0o120000,
                        TreeMode::Gitlink => 0o160000,
                    };
                    TreeRow {
                        mode,
                        kind: mode_kind(entry.mode),
                        id: entry.oid.into(),
                        name: entry.name,
                    }
                })
                .collect()
        })
    }
}

fn mode_kind(mode: TreeMode) -> ObjectKind {
    match mode {
        TreeMode::Tree => ObjectKind::Tree,
        TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
        TreeMode::Gitlink => ObjectKind::Commit,
    }
}

pub(crate) fn split_once(bytes: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == delimiter)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

/// Decode a C-style Git pathname, returning bytes following the closing quote.
pub fn quoted_path(mut input: &[u8]) -> Result<(Vec<u8>, &[u8]), Error> {
    let invalid = || store_corrupt("Malformed quoted path");
    input = input.strip_prefix(b"\"").ok_or_else(invalid)?;
    let mut out = Vec::new();
    while let Some((&byte, rest)) = input.split_first() {
        input = rest;
        match byte {
            b'"' => return Ok((out, input)),
            b'\\' => {
                let (&escape, rest) = input.split_first().ok_or_else(invalid)?;
                input = rest;
                out.push(match escape {
                    b'a' => 7,
                    b'b' => 8,
                    b't' => 9,
                    b'n' => 10,
                    b'v' => 11,
                    b'f' => 12,
                    b'r' => 13,
                    b'"' | b'\\' => escape,
                    b'0'..=b'3' => {
                        let [second @ b'0'..=b'7', third @ b'0'..=b'7', rest @ ..] = input else {
                            return Err(invalid());
                        };
                        input = rest;
                        (escape - b'0') * 64 + (*second - b'0') * 8 + (*third - b'0')
                    }
                    _ => return Err(invalid()),
                });
            }
            _ => out.push(byte),
        }
    }
    Err(invalid())
}

impl Repository {
    /// Discover a repository with either native reference backend.
    pub fn discover_scripting(directory: &std::path::Path) -> Result<Self, Error> {
        Ok(Self {
            inner: store::Repository::discover_transport(directory)?,
        })
    }

    pub fn mktree(&self, input: &[u8], nul: bool, allow_missing: bool) -> Result<ObjectId, Error> {
        let invalid = || store_corrupt("Malformed mktree entry");
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut objects = ObjectReader::new(self)?;
        let separator = if nul { 0 } else { b'\n' };
        if nul && !input.is_empty() && !input.ends_with(&[0]) {
            return Err(invalid());
        }
        let input = input.strip_suffix(&[separator]).unwrap_or(input);
        for line in input
            .split(|&byte| byte == separator)
            .take(if input.is_empty() { 0 } else { usize::MAX })
        {
            let (header, path) = split_once(line, b'\t').ok_or_else(invalid)?;
            let (mode, rest) = split_once(header, b' ').ok_or_else(invalid)?;
            let (kind, hex) = split_once(rest, b' ').ok_or_else(invalid)?;
            let mode = tree_mode(
                u32::from_str_radix(std::str::from_utf8(mode).map_err(|_| invalid())?, 8)
                    .map_err(|_| invalid())?,
            )?;
            let kind = parse_kind(kind)?;
            if kind != mode_kind(mode) {
                return Err(Error::UnexpectedKind {
                    expected: mode_kind(mode),
                    actual: kind,
                });
            }
            let id = ObjectId::from_hex(hex)?;
            if id.kind() != self.object_hash() || id.is_null() {
                return Err(invalid());
            }
            match objects.by_id(id) {
                Ok(object) if object.kind != kind => {
                    return Err(Error::UnexpectedKind {
                        expected: kind,
                        actual: object.kind,
                    });
                }
                Ok(_) => {}
                Err(Error::MissingObject(_)) if allow_missing || mode == TreeMode::Gitlink => {}
                Err(error) => return Err(error),
            }
            let name = if !nul && path.starts_with(b"\"") {
                let (name, suffix) = quoted_path(path)?;
                if !suffix.is_empty() {
                    return Err(invalid());
                }
                name
            } else {
                path.to_vec()
            };
            crate::inspection::validate_path(&name)?;
            if name.contains(&b'/') {
                return Err(Error::InvalidPath(name));
            }
            names.push(name);
            values.push((mode, id));
        }
        let mut children = values
            .into_iter()
            .zip(&names)
            .map(|((mode, id), name)| TreeEntry {
                mode,
                name,
                oid: id.oid(),
            })
            .collect::<Vec<_>>();
        children.sort_unstable_by(tree::compare);
        let mut unique = BTreeSet::new();
        if children.iter().any(|entry| !unique.insert(entry.name)) {
            return Err(invalid());
        }
        self.write_loose_object(
            ObjectKind::Tree,
            &encode_tree(&children, self.object_hash())?,
        )
    }

    pub fn scripting_refs(&self, patterns: &[Vec<u8>]) -> Result<Vec<Reference>, Error> {
        let refs = self.references()?;
        let mut budget = crate::store::glob::budget();
        let mut selected = Vec::new();
        for reference in refs {
            let name = &reference.name;
            let mut matched = patterns.is_empty();
            for pattern in patterns {
                budget = budget
                    .checked_sub((name.len() + 1).saturating_mul(pattern.len()))
                    .ok_or(Error::UnsupportedCapability("reference pattern work limit"))?;
                if name == pattern
                    || name
                        .strip_prefix(pattern.as_slice())
                        .is_some_and(|suffix| suffix.starts_with(b"/") || pattern.ends_with(b"/"))
                    || crate::store::glob::wild(pattern, name, false, true)
                {
                    matched = true;
                    break;
                }
            }
            if matched {
                selected.push(reference);
            }
        }
        Ok(selected)
    }
}
