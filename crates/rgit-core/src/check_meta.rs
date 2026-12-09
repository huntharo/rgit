//! Read-only index-aware diagnostics over the anchored metadata engines.
use crate::fsx::Kind;
use crate::inspection::{InspectionObjects, store_corrupt, validate_path};
use crate::store::attributes::{Attribute, unquote, valid_name};
use crate::store::ignore::IgnoreMatch;
use crate::{Error, IndexEntry, ObjectKind, Repository};

pub struct MetadataQuery<'a> {
    repo: &'a Repository,
    index: Vec<IndexEntry>,
    objects: Option<InspectionObjects>,
}

impl Repository {
    pub fn metadata_query(&self, use_index: bool) -> Result<MetadataQuery<'_>, Error> {
        Ok(MetadataQuery {
            repo: self,
            index: if use_index {
                self.index_entries()?
            } else {
                Vec::new()
            },
            objects: if use_index {
                Some(InspectionObjects::new(self, &self.common_anchor()?)?)
            } else {
                None
            },
        })
    }
}

impl MetadataQuery<'_> {
    fn entry(&self, path: &[u8]) -> Option<&IndexEntry> {
        let pos = self
            .index
            .partition_point(|entry| entry.path.as_slice() < path);
        self.index.get(pos).filter(|entry| entry.path == path)
    }

    fn validate_path(&self, path: &[u8]) -> Result<(), Error> {
        validate_path(path)?;
        for (offset, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
            if self
                .entry(&path[..offset])
                .is_some_and(|entry| entry.mode == 0o160000)
            {
                return Err(store_corrupt("Path is in a submodule"));
            }
        }
        Ok(())
    }

    pub fn check_ignore(&self, path: &[u8]) -> Result<Option<IgnoreMatch>, Error> {
        let leaf = path.strip_suffix(b"/").unwrap_or(path);
        if leaf == b"." {
            return Ok(None);
        }
        self.validate_path(leaf)?;
        if self.entry(leaf).is_some_and(|entry| !entry.intent_to_add) {
            return Ok(None);
        }
        let directory = leaf.len() != path.len()
            || self
                .repo
                .worktree_anchor()?
                .lstat(leaf)?
                .is_some_and(|meta| meta.kind == Kind::Dir);
        Ok(self.repo.inner.ignore_match(path, directory)?)
    }

    pub fn check_attributes(
        &mut self,
        path: &[u8],
        names: &[&[u8]],
        all: bool,
    ) -> Result<Vec<(Vec<u8>, Attribute)>, Error> {
        let leaf = path.strip_suffix(b"/").unwrap_or(path);
        self.validate_path(leaf)?;
        if names.iter().any(|name| !valid_name(name)) {
            return Err(store_corrupt("Invalid attribute name"));
        }
        let index = &self.index;
        let objects = &mut self.objects;
        let (mut attrs, order) = self.repo.inner.attribute_query(path, all, |name| {
            let pos = index.partition_point(|entry| entry.path.as_slice() < name);
            let Some(entry) = index.get(pos).filter(|entry| {
                entry.path == name && entry.stage == 0 && matches!(entry.mode, 0o100644 | 0o100755)
            }) else {
                return Ok(None);
            };
            let Some(objects) = objects else {
                return Ok(None);
            };
            let (kind, bytes) = objects.read(entry.id)?;
            if kind != ObjectKind::Blob {
                return Err(store_corrupt("Attributes index entry is not a blob").into());
            }
            Ok(Some(bytes))
        })?;
        if all {
            return Ok(order
                .into_iter()
                .filter_map(|name| {
                    let value = attrs.remove(&name)?;
                    (value != Attribute::Unspecified).then_some((name, value))
                })
                .collect());
        }
        Ok(names
            .iter()
            .map(|&name| {
                (
                    name.to_vec(),
                    attrs.get(name).cloned().unwrap_or(Attribute::Unspecified),
                )
            })
            .collect())
    }
}

/// Read a Git C-quoted pathname from a line-oriented pathname stream.
pub fn decode_path_line(line: &[u8]) -> Result<Vec<u8>, Error> {
    let Some(quoted) = line.strip_prefix(b"\"") else {
        return Ok(line.to_vec());
    };
    match unquote(quoted) {
        Some((path, [])) => Ok(path),
        _ => Err(store_corrupt("Invalid quoted pathname")),
    }
}
