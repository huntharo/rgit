//! Read-only reference, index and tree listings.

use crate::{
    BStr, Error, IndexEntry, ObjectId, ObjectKind, Reference, Repository,
    diff::WorktreeRead,
    inspection::{
        InspectionObjects, decode_tree, tree_mode_bits, validate_git_path, validate_path,
    },
    log_show::matches_path,
    status::{UntrackedMode, join, untracked_paths_filtered, walk_worktree},
    store::{self, odb::ReadSession},
};
use rgit_kernel::tree::TreeMode;

#[derive(Default)]
pub struct FileSelection {
    pub cached: bool,
    pub others: bool,
    pub ignored: bool,
    pub modified: bool,
    pub deleted: bool,
    pub stage: bool,
    pub sparse: bool,
    pub unmerged: bool,
    pub exclude_standard: bool,
}

pub struct FileListing {
    pub others: Vec<Vec<u8>>,
    pub index: Vec<IndexEntry>,
}

#[derive(Default)]
pub struct TreeSelection {
    pub recursive: bool,
    pub directories_only: bool,
    pub include_directories: bool,
    pub long: bool,
}

pub struct TreeListing {
    pub path: Vec<u8>,
    pub mode: u32,
    pub kind: ObjectKind,
    pub id: ObjectId,
    pub size: Option<usize>,
}

impl Repository {
    pub fn reference_exists(&self, name: &[u8]) -> Result<bool, Error> {
        Ok(self.inner.raw_ref_exists(name)?)
    }

    pub fn show_references(
        &self,
        names: &[Vec<u8>],
        verify: bool,
        heads: bool,
        tags: bool,
        dereference: bool,
    ) -> Result<Vec<(Reference, Option<ObjectId>)>, Error> {
        let refs = if verify {
            names
                .iter()
                .map(|name| {
                    let oid = self
                        .inner
                        .exact_ref_id(name)?
                        .ok_or_else(|| store::Error::MissingRef(name.clone()))?;
                    Ok(store::refs::Reference {
                        name: name.clone(),
                        oid,
                        peeled: None,
                    })
                })
                .collect::<Result<_, store::Error>>()?
        } else {
            self.inner.query_refs(
                |name| {
                    (!heads && !tags
                        || heads && name.starts_with(b"refs/heads/")
                        || tags && name.starts_with(b"refs/tags/"))
                        && (names.is_empty()
                            || names.iter().any(|pattern| {
                                name.strip_suffix(pattern.as_slice()).is_some_and(|prefix| {
                                    prefix.is_empty() || prefix.ends_with(b"/")
                                })
                            }))
                },
                true,
            )?
        };
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        refs.into_iter()
            .map(|reference| {
                let object = reader.read(reference.oid)?;
                let peeled = if reference.peeled.is_some()
                    || dereference && object.kind == ObjectKind::Tag.kernel()
                {
                    let (actual, _) = reader.peel(reference.oid, None)?;
                    if reference
                        .peeled
                        .is_some_and(|recorded| recorded != actual || actual == reference.oid)
                    {
                        return Err(store::Error::Malformed("packed reference peeled ID").into());
                    }
                    dereference.then(|| actual.into())
                } else {
                    None
                };
                Ok((
                    Reference {
                        name: reference.name,
                        id: reference.oid.into(),
                    },
                    peeled,
                ))
            })
            .collect()
    }

    pub fn list_files(
        &self,
        selection: &FileSelection,
        paths: &[Vec<u8>],
    ) -> Result<FileListing, Error> {
        let opts = selection;
        if opts.ignored && (!(opts.cached || opts.others) || !opts.exclude_standard) {
            return Err(Error::UnsupportedCapability(
                "ls-files --ignored requires --cached or --others and --exclude-standard",
            ));
        }
        let cached = opts.cached
            || opts.stage
            || opts.unmerged
            || !(opts.others || opts.modified || opts.deleted);
        let inspect_worktree = opts.others || opts.modified || opts.deleted || opts.ignored;
        let entries = if opts.sparse && !inspect_worktree && paths.is_empty() {
            crate::inspection::entries(&self.read_index_raw_anchored(&self.git_dir_anchor()?)?)
        } else {
            self.index_entries()?
        };
        let mut listing = FileListing {
            others: Vec::new(),
            index: Vec::new(),
        };
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let selector = specs.selector();
        let selected = |path: &[u8]| selector.select(path);
        if !inspect_worktree {
            listing.index = entries
                .into_iter()
                .filter(|entry| selected(&entry.path) && (!opts.unmerged || entry.stage != 0))
                .collect();
            selector.check()?;
            return Ok(listing);
        }

        let anchor = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let mut ignored = store::ignore::IgnoreCache::default();
        let mut is_ignored = |path: &[u8], directory| {
            Ok(ignored
                .matching(&self.inner, path, directory)?
                .is_some_and(|entry| entry.ignored))
        };
        if opts.others {
            let walk = walk_worktree(&anchor)?;
            let (others, ignored) = untracked_paths_filtered(
                &entries,
                UntrackedMode::All,
                opts.ignored,
                &walk,
                self.config_bool("core.ignorecase")?.unwrap_or(false),
                |path, is_dir| {
                    if opts.exclude_standard {
                        is_ignored(path, is_dir)
                    } else {
                        Ok(false)
                    }
                },
                (!specs.is_empty()).then_some(&specs),
            )?;
            let files = if opts.ignored { ignored } else { others };
            listing
                .others
                .extend(files.into_iter().filter(|path| selected(path)));
        }
        let mut worktree = opts
            .modified
            .then(|| WorktreeRead::new(self, &anchor, &common, &entries, std::iter::empty()))
            .transpose()?;
        for entry in entries.into_iter().filter(|entry| selected(&entry.path)) {
            if opts.ignored && !is_ignored(&entry.path, false)? {
                continue;
            }
            if cached && (!opts.unmerged || entry.stage != 0) {
                listing.index.push(entry.clone());
            }
            if opts.modified || opts.deleted {
                let code = if let Some(reader) = &mut worktree {
                    reader.change(&entry)?.map(|(code, _)| code)
                } else if !entry.skip_worktree
                    && !entry.assume_unchanged
                    && (!crate::status::tracked_parents(&anchor, &entry.path, |_| Ok(()))?
                        || anchor.lstat(&entry.path)?.is_none_or(|meta| {
                            meta.kind == crate::fsx::Kind::Dir && entry.mode != 0o160000
                        }))
                {
                    Some(b'D')
                } else {
                    None
                };
                if opts.deleted && code == Some(b'D') {
                    listing.index.push(entry.clone());
                }
                if opts.modified && (code.is_some() || entry.stage != 0) {
                    listing.index.push(entry);
                }
            }
        }
        selector.check()?;
        Ok(listing)
    }

    pub fn list_tree(
        &self,
        revision: &BStr,
        opts: &TreeSelection,
        paths: &[Vec<u8>],
    ) -> Result<Vec<TreeListing>, Error> {
        validate_query_paths(paths)?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        crate::write::failpoint("inspect.before-tree-read")?;
        let id = self.inspection_revision(&git, &common, revision)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let root = objects.tree(id, self.object_hash())?;
        let mut pending = Vec::new();
        let load = |parent: &[u8], data: &[u8], pending: &mut Vec<_>| -> Result<(), Error> {
            for entry in decode_tree(data, self.object_hash())?.into_iter().rev() {
                let path = join(parent, entry.name);
                validate_path(&path)?;
                pending.push((path, entry.mode, entry.oid));
            }
            Ok(())
        };
        load(b"", &root, &mut pending)?;
        let mut result = Vec::new();
        let mut visits = 0;
        while let Some((path, mode, id)) = pending.pop() {
            visits += 1;
            if visits > 1_000_000 {
                return Err(Error::UnsupportedCapability("ls-tree entry limit"));
            }
            let tree = mode == TreeMode::Tree;
            let selected = paths.is_empty() || paths.iter().any(|spec| matches_path(spec, &path));
            let toward_path = tree
                && paths.iter().any(|spec| {
                    spec.strip_prefix(path.as_slice())
                        .is_some_and(|tail| tail.starts_with(b"/"))
                });
            let descend = tree && (toward_path || selected && opts.recursive);
            let recursive_parent = toward_path && opts.recursive && opts.directories_only;
            if (selected || toward_path && opts.include_directories || recursive_parent)
                && if tree {
                    !descend || opts.include_directories || opts.directories_only
                } else {
                    !opts.directories_only
                }
            {
                let kind = match mode {
                    TreeMode::Tree => ObjectKind::Tree,
                    TreeMode::Gitlink => ObjectKind::Commit,
                    TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
                };
                let size = if opts.long && kind == ObjectKind::Blob {
                    Some(objects.read(id.into())?.1.len())
                } else {
                    None
                };
                result.push(TreeListing {
                    path: path.clone(),
                    mode: tree_mode_bits(mode),
                    kind,
                    id: id.into(),
                    size,
                });
            }
            if descend {
                let (actual, data) = objects.read(id.into())?;
                if actual != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
                load(&path, &data, &mut pending)?;
            }
        }
        Ok(result)
    }
}

fn validate_query_paths(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        if path != b"." {
            // Selectors are matched against validated entries in memory.
            validate_git_path(path.strip_suffix(b"/").unwrap_or(path))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::glob::METADATA_WORK;
    use std::fs;

    #[test]
    fn query_pathspecs_allow_globs_with_windows_filename_rules() -> Result<(), Error> {
        for spec in [
            b"*.ignore".as_slice(),
            b"dir/file?.txt",
            b"dir/[ab]*",
            b".",
            b"dir/",
        ] {
            validate_query_paths(&[spec.to_vec()])?;
        }
        #[cfg(windows)]
        assert!(matches!(
            validate_path(b"*.ignore"),
            Err(Error::InvalidPath(_))
        ));

        for spec in [
            b"".as_slice(),
            b"/file",
            b"../*.ignore",
            b"dir/../*",
            b"dir//*.ignore",
            b".GiT/*",
            b"dir/git~1/*",
            b"dir/file\0*",
        ] {
            assert!(
                matches!(
                    validate_query_paths(&[spec.to_vec()]),
                    Err(Error::InvalidPath(_))
                ),
                "accepted {spec:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn untracked_listing_reuses_compiled_ignore_rules() -> Result<(), Box<dyn std::error::Error>> {
        let mut counts = Vec::new();
        for n in [10, 100, 1000] {
            let root = tempfile::tempdir()?;
            let repo = crate::write::init(root.path(), &crate::write::InitOptions::default())?;
            let mut rules = String::new();
            for i in 0..n {
                rules.push_str(&format!("skip-{i:04}.txt\n"));
                fs::write(root.path().join(format!("skip-{i:04}.txt")), [])?;
                fs::write(root.path().join(format!("keep-{i:04}.txt")), [])?;
            }
            fs::write(root.path().join(".gitignore"), rules)?;
            METADATA_WORK.with(|work| work.set(0));
            let rows = repo.list_files(
                &FileSelection {
                    others: true,
                    exclude_standard: true,
                    ..FileSelection::default()
                },
                &[],
            )?;
            assert_eq!(rows.others.len(), n + 1);
            counts.push(METADATA_WORK.with(std::cell::Cell::get));
        }
        for pair in counts.windows(2) {
            assert!(pair[0] > 0 && pair[1] <= 11 * pair[0], "{pair:?}");
        }
        Ok(())
    }
}
