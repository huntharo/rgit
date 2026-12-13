//! Read-only index-aware diagnostics over the anchored metadata engines.
use std::sync::Mutex;

use crate::fsx::Kind;
use crate::inspection::{InspectionObjects, find_tree_entry, store_corrupt, validate_path};
use crate::store::attributes::{Attribute, AttributeCache, unquote, valid_name};
use crate::store::ignore::{IgnoreCache, IgnoreMatch};
use crate::{Error, IndexEntry, ObjectKind, Repository};

/// One batch of diagnostics over an index snapshot and cached metadata sources.
pub struct MetadataQuery<'a> {
    repo: &'a Repository,
    index: Vec<IndexEntry>,
    objects: Option<InspectionObjects>,
    ignore: Mutex<IgnoreCache>,
    attributes: AttributeCache,
    source_tree: Option<crate::ObjectId>,
}

impl Repository {
    pub fn metadata_query(&self, use_index: bool) -> Result<MetadataQuery<'_>, Error> {
        Ok(MetadataQuery {
            repo: self,
            ignore: Mutex::default(),
            attributes: AttributeCache::default(),
            source_tree: None,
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
    /// Select a diagnostic source before reading any path. Tree lookups
    /// visit only ancestor .gitattributes files and use the batch rule cache.
    pub fn attribute_sources(
        mut self,
        settings: &[crate::store::config_stack::Setting],
        source: Option<&crate::BStr>,
        cached: bool,
    ) -> Result<Self, Error> {
        let setting = |section: &[u8], key: &[u8]| {
            settings.iter().rev().find(|s| {
                s.entry.section.as_ref() == section
                    && s.entry.subsection.is_none()
                    && s.entry.name == key
            })
        };
        self.attributes.ignore_case = setting(b"core", b"ignorecase")
            .map(|s| s.entry.boolean())
            .transpose()?;
        self.attributes
            .configure(&self.repo.inner, setting(b"core", b"attributesfile"))?;
        let configured = setting(b"attr", b"tree").and_then(|s| s.entry.value.as_deref());
        if let Some(revision) = source.or_else(|| configured.map(crate::BStr::new)) {
            let git = self.repo.git_dir_anchor()?;
            let common = self.repo.common_anchor()?;
            let resolve = || -> Result<_, Error> {
                let id = self.repo.inspection_revision(&git, &common, revision)?;
                let mut objects = InspectionObjects::new(self.repo, &common)?;
                let tree = objects.tree_id(id, self.repo.object_hash())?;
                Ok((objects, tree))
            };
            match resolve() {
                Ok((objects, tree)) if !cached => {
                    self.objects = Some(objects);
                    self.source_tree = Some(tree);
                    self.attributes.index_only = true;
                }
                Err(error) if source.is_some() => return Err(error),
                _ => {}
            }
        }
        if cached {
            self.attributes.index_only = true;
        }
        Ok(self)
    }

    /// Read attributes only from the index, ignoring worktree files.
    pub fn index_attributes_only(mut self) -> Self {
        self.attributes.index_only = true;
        self
    }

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
        Ok(self
            .ignore
            .lock()
            .map_err(|_| store_corrupt("Ignore cache lock poisoned"))?
            .matching(&self.repo.inner, path, directory)?)
    }

    fn object_mode(&self, path: &[u8]) -> Result<Attribute, Error> {
        let leaf = path.strip_suffix(b"/").unwrap_or(path);
        let mode = if self.attributes.index_only && self.source_tree.is_none() {
            let Some(entry) = self.entry(path).filter(|entry| entry.stage == 0) else {
                return Ok(Attribute::Unspecified);
            };
            entry.mode
        } else {
            let meta = self
                .repo
                .worktree_anchor()?
                .lstat(leaf)?
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
            if path != leaf && meta.kind != Kind::Dir {
                return Err(std::io::Error::from(std::io::ErrorKind::NotADirectory).into());
            }
            match meta.kind {
                Kind::Dir if self.entry(leaf).is_some_and(|entry| entry.mode == 0o160000) => {
                    0o160000
                }
                Kind::Dir => 0o040000,
                Kind::Symlink => 0o120000,
                Kind::File { executable: true } => 0o100755,
                Kind::File { executable: false } => 0o100644,
                Kind::Other => return Ok(Attribute::Unspecified),
            }
        };
        Ok(Attribute::Value(format!("{mode:06o}").into_bytes()))
    }

    pub fn check_attributes(
        &mut self,
        path: &[u8],
        names: &[&[u8]],
        all: bool,
    ) -> Result<Vec<(Vec<u8>, Attribute)>, Error> {
        let leaf = path.strip_suffix(b"/").unwrap_or(path);
        if leaf != b"." {
            self.validate_path(leaf)?;
        }
        if names.iter().any(|name| !valid_name(name)) {
            return Err(store_corrupt("Invalid attribute name"));
        }
        let index = &self.index;
        let objects = &mut self.objects;
        let (mut attrs, order) = self.attributes.query(&self.repo.inner, path, all, |name| {
            let Some(objects) = objects else {
                return Ok(None);
            };
            let id = if let Some(tree) = self.source_tree {
                use rgit_kernel::tree::TreeMode;
                let Some((TreeMode::File | TreeMode::Executable, id)) =
                    find_tree_entry(objects, tree, name)?
                else {
                    return Ok(None);
                };
                id
            } else {
                let pos = index.partition_point(|entry| entry.path.as_slice() < name);
                let Some(entry) = index.get(pos).filter(|entry| {
                    entry.path == name
                        && entry.stage == 0
                        && matches!(entry.mode, 0o100644 | 0o100755)
                }) else {
                    return Ok(None);
                };
                entry.id
            };
            let (kind, bytes) = objects.read(id)?;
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
        if names.contains(&b"builtin_objectmode".as_slice()) {
            attrs.insert(b"builtin_objectmode".to_vec(), self.object_mode(path)?);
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
