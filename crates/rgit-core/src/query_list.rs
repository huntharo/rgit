//! Read-only reference, index and tree listings.

use crate::{
    BStr, Error, IndexEntry, ObjectId, ObjectKind, Reference, Repository,
    diff::WorktreeRead,
    inspection::{
        InspectionObjects, decode_tree, tree_mode_bits, validate_git_path, validate_path,
    },
    log_show::matches_path,
    status::{UntrackedMode, WalkEntry, join, untracked_paths_filtered, walk_worktree},
    store::{self, odb::ReadSession},
};
use rgit_kernel::tree::TreeMode;

#[derive(Default)]
pub struct FileSelection {
    pub recurse_submodules: bool,
    pub with_tree: Option<Vec<u8>>,
    pub resolve_undo: bool,
    pub debug: bool,
    pub error_unmatch: bool,
    pub exclude_per_directory: Option<Vec<u8>>,
    pub cached: bool,
    pub others: bool,
    pub ignored: bool,
    pub modified: bool,
    pub deleted: bool,
    pub stage: bool,
    pub sparse: bool,
    pub unmerged: bool,
    pub exclude_standard: bool,
    /// List untracked paths that a checkout of the index would remove.
    pub killed: bool,
    /// Show a wholly untracked directory once, as `dir/`.
    pub directory: bool,
    /// With `directory`, omit untracked directories that contain no file.
    pub no_empty_directory: bool,
    /// `--exclude` patterns, highest precedence, relative to the top level.
    pub excludes: Vec<Vec<u8>>,
    /// Contents of `--exclude-from` files, below per-directory `.gitignore`.
    pub exclude_files: Vec<Vec<u8>>,
    /// Report index and worktree line endings and text attributes.
    pub eol: bool,
}

pub struct FileListing {
    pub others: Vec<Vec<u8>>,
    pub unmatched: Vec<usize>,
    /// Stat words in on-disk order for --debug, keyed by path and stage.
    pub stats: std::collections::BTreeMap<(Vec<u8>, u32), [u32; 10]>,
    /// Untracked paths in the way of the index (`-k`), sorted.
    pub killed: Vec<Vec<u8>>,
    pub index: Vec<IndexEntry>,
    /// One `ls-files -t` tag per `index` row: `H` cached, `M` unmerged,
    /// `S` skip-worktree, `R` deleted and `C` modified.
    pub tags: Vec<u8>,
    /// With `FileSelection::eol`, one record per `others` row.
    pub others_eol: Vec<LineEndings>,
    /// With `FileSelection::eol`, one record per `index` row.
    pub index_eol: Vec<LineEndings>,
}

/// `ls-files --eol` facts: `lf`, `crlf`, `mixed`, `none`, `-text` or empty.
pub struct LineEndings {
    pub index: &'static str,
    pub worktree: &'static str,
    pub attributes: Vec<u8>,
}

/// A refused `ls-files` option combination, reported verbatim.
#[derive(Debug)]
pub struct ListingError(pub &'static str);

impl std::fmt::Display for ListingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ListingError {}

#[derive(Default)]
struct TextStats {
    seen: bool,
    nul: usize,
    lone_cr: usize,
    lone_lf: usize,
    crlf: usize,
    printable: usize,
    nonprintable: usize,
    pending_cr: bool,
    final_ctrl_z: bool,
}

impl TextStats {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.seen = true;
            self.final_ctrl_z = byte == 26;
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    self.crlf += 1;
                    continue;
                }
                self.lone_cr += 1;
            }
            match byte {
                b'\r' => self.pending_cr = true,
                b'\n' => self.lone_lf += 1,
                0 => self.nul += 1,
                127 => self.nonprintable += 1,
                8 | 9 | 12 | 27 => self.printable += 1,
                byte if byte < 32 => self.nonprintable += 1,
                _ => self.printable += 1,
            }
        }
    }

    fn class(mut self) -> &'static str {
        if self.pending_cr {
            self.lone_cr += 1;
        }
        if self.final_ctrl_z {
            self.nonprintable -= 1;
        }
        if !self.seen {
            "none"
        } else if self.nul > 0 || self.lone_cr > 0 || (self.printable >> 7) < self.nonprintable {
            "-text"
        } else if self.crlf > 0 && self.lone_lf > 0 {
            "mixed"
        } else if self.crlf > 0 {
            "crlf"
        } else if self.lone_lf > 0 {
            "lf"
        } else {
            "none"
        }
    }
}

fn text_class(bytes: &[u8]) -> &'static str {
    let mut stats = TextStats::default();
    stats.feed(bytes);
    stats.class()
}

#[derive(Default)]
pub struct TreeSelection {
    pub recursive: bool,
    pub directories_only: bool,
    pub include_directories: bool,
    pub long: bool,
}

/// A depth-limited listing may return the prefix preceding the first
/// disallowed descent. Missing or corrupt trees never return partial rows.
pub struct TreeWalk {
    pub rows: Vec<TreeListing>,
    pub depth_exceeded: bool,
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
        include_head: bool,
    ) -> Result<Vec<(Reference, Option<ObjectId>)>, Error> {
        let mut refs = if verify {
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
        if include_head
            && !verify
            && let Some(oid) = self.inner.exact_ref_id(b"HEAD")?
        {
            refs.insert(
                0,
                store::refs::Reference {
                    name: b"HEAD".to_vec(),
                    oid,
                    peeled: None,
                },
            );
        }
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
        let has_excludes = opts.exclude_standard
            || opts.exclude_per_directory.is_some()
            || !opts.excludes.is_empty()
            || !opts.exclude_files.is_empty();
        if opts.ignored && !(opts.cached || opts.others) {
            return Err(Error::Other(Box::new(ListingError(
                "ls-files -i must be used with either -o or -c",
            ))));
        }
        if opts.ignored && !has_excludes {
            return Err(Error::Other(Box::new(ListingError(
                "ls-files --ignored needs some exclude pattern",
            ))));
        }
        let cached = opts.cached
            || opts.stage
            || opts.unmerged
            || !(opts.others || opts.modified || opts.deleted || opts.killed || opts.resolve_undo);
        let inspect_worktree =
            opts.others || opts.modified || opts.deleted || opts.ignored || opts.killed;
        if let Some(name) = &opts.exclude_per_directory {
            validate_path(name)?;
            if name.contains(&b'/') {
                return Err(Error::UnsupportedCapability(
                    "exclude filename containing a directory",
                ));
            }
        }
        let mut stats = std::collections::BTreeMap::new();
        let mut undo = Vec::new();
        let mut entries = if opts.recurse_submodules {
            if inspect_worktree || opts.unmerged || opts.eol || opts.sparse {
                return Err(Error::UnsupportedCapability(
                    "recursive ls-files requires cached or stage output",
                ));
            }
            let mut entries = Vec::new();
            self.recursive_entries(b"", 0, &mut entries)?;
            entries
        } else if opts.debug
            || opts.resolve_undo
            || (opts.sparse && !inspect_worktree && paths.is_empty() && !opts.eol)
        {
            let git = self.git_dir_anchor()?;
            let state = if opts.sparse && !inspect_worktree && paths.is_empty() && !opts.eol {
                self.read_index_raw_anchored(&git)?
            } else {
                self.read_index_anchored(&git)?
            };
            if opts.debug {
                for row in &state.entries {
                    stats.insert(
                        (row.path.clone(), u32::from(row.stage)),
                        row.kernel_entry().stat,
                    );
                }
            }
            if opts.resolve_undo {
                for record in &state.resolve_undo.records {
                    for (stage, value) in (1..=3).zip(record.stages) {
                        if let Some((mode, id)) = value {
                            undo.push(IndexEntry {
                                path: record.path.clone(),
                                stage,
                                mode,
                                id: id.into(),
                                assume_unchanged: false,
                                skip_worktree: false,
                                intent_to_add: false,
                            });
                        }
                    }
                }
            }
            crate::inspection::entries(&state)
        } else {
            self.index_entries()?
        };
        // A sparse checkout can contain a path materialized by checkout-index.
        // Report that file as present without rewriting the stored skip bit.
        if !opts.sparse
            && entries.iter().any(|e| e.skip_worktree)
            && self.config_bool("core.sparseCheckout")? == Some(true)
            && self.work_dir().is_some()
        {
            let wt = self.worktree_anchor()?;
            for entry in entries.iter_mut().filter(|e| e.skip_worktree) {
                if crate::status::tracked_parents(&wt, &entry.path, |_| Ok(()))?
                    && wt.lstat(&entry.path)?.is_some()
                {
                    entry.skip_worktree = false;
                }
            }
        }
        if let Some(tree) = &opts.with_tree {
            if opts.stage || opts.unmerged || opts.recurse_submodules {
                return Err(Error::UnsupportedCapability(
                    "ls-files --with-tree with stage, unmerged or recursion",
                ));
            }
            // Only a stage-zero row hides the historical entry. Other
            // stages sort after the overlay, retaining their original order.
            for row in &mut entries {
                if row.stage != 0 {
                    row.stage = 3;
                }
            }
            let mut extra = self.tree_entries(BStr::new(tree))?;
            extra.retain(|item| {
                entries
                    .binary_search_by(|row| row.path.cmp(&item.path).then(row.stage.cmp(&0)))
                    .is_err()
            });
            for item in &mut extra {
                item.stage = 1;
            }
            entries.extend(extra);
            entries.sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
        }
        let mut listing = FileListing {
            stats,
            unmatched: Vec::new(),
            others: Vec::new(),
            killed: Vec::new(),
            index: Vec::new(),
            tags: Vec::new(),
            others_eol: Vec::new(),
            index_eol: Vec::new(),
        };
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let selector = specs.selector();
        let selected = |path: &[u8]| selector.select(path);
        let finish = |mut listing: FileListing| -> Result<FileListing, Error> {
            for entry in undo {
                if selected(&entry.path) {
                    listing.tags.push(b'U');
                    listing.index.push(entry);
                }
            }
            selector.check()?;
            if opts.error_unmatch && !paths.is_empty() {
                let mut hits = vec![false; specs.items().len()];
                for path in listing
                    .others
                    .iter()
                    .chain(&listing.killed)
                    .chain(listing.index.iter().map(|e| &e.path))
                {
                    specs.matches_marking(path, &mut hits)?;
                }
                listing.unmatched = specs.unmatched_indices(&hits);
            }
            self.fill_line_endings(opts, &mut listing)?;
            Ok(listing)
        };
        if !inspect_worktree {
            for entry in entries {
                if cached && selected(&entry.path) && (!opts.unmerged || entry.stage != 0) {
                    listing.tags.push(cached_tag(&entry));
                    listing.index.push(entry);
                }
            }
            return finish(listing);
        }

        let anchor = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let fold = self.config_bool("core.ignorecase")?.unwrap_or(false);
        let command_line = (!opts.excludes.is_empty())
            .then(|| store::ignore::IgnoreRules::new(&opts.excludes.join(&b'\n'), fold));
        let exclude_files: Vec<_> = opts
            .exclude_files
            .iter()
            .map(|bytes| store::ignore::IgnoreRules::new(bytes, fold))
            .collect();
        let mut ignored = store::ignore::IgnoreCache::default();
        let mut is_ignored = |path: &[u8], directory| -> Result<bool, Error> {
            if !has_excludes {
                return Ok(false);
            }
            Ok(ignored
                .matching_with(
                    &self.inner,
                    path,
                    directory,
                    (opts.exclude_standard, opts.exclude_per_directory.as_deref()),
                    command_line.as_ref(),
                    &exclude_files,
                )?
                .is_some_and(|entry| entry.ignored))
        };
        let walk = if opts.others || opts.killed {
            walk_worktree(&anchor)?
        } else {
            Vec::new()
        };
        if opts.others {
            let mode = if opts.directory {
                UntrackedMode::Normal
            } else {
                UntrackedMode::All
            };
            let (others, ignored_paths) = untracked_paths_filtered(
                &entries,
                mode,
                opts.ignored,
                &walk,
                fold,
                |path, is_dir| is_ignored(path, is_dir),
                (!specs.is_empty()).then_some(&specs),
            )?;
            let mut files = if opts.ignored { ignored_paths } else { others };
            if opts.directory && !opts.ignored && !opts.no_empty_directory {
                // The filtered walk already reports nonempty directories.
                // Only the default mode also reports empty or fully ignored ones.
                for mut shown in untracked_directories(&entries, &walk) {
                    shown.push(b'/');
                    if !files
                        .range(shown.clone()..)
                        .next()
                        .is_some_and(|path| path.starts_with(&shown))
                        && !is_ignored(&shown[..shown.len() - 1], true)?
                    {
                        files.insert(shown);
                    }
                }
            }
            listing
                .others
                .extend(files.into_iter().filter(|path| selected(path)));
        }
        if opts.killed {
            listing.killed = killed_paths(&entries, &walk)
                .into_iter()
                .filter(|path| selected(path))
                .collect();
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
                listing.tags.push(cached_tag(&entry));
                listing.index.push(entry.clone());
            }
            if opts.modified || opts.deleted {
                let code = if let Some(reader) = &mut worktree {
                    reader.change(&entry)?.map(|(code, _)| code)
                } else {
                    None
                };
                // A directory in place of a file is a change for diff-files,
                // but the path still exists for ls-files --deleted.
                if opts.deleted
                    && !entry.skip_worktree
                    && !entry.assume_unchanged
                    && (worktree.is_none() || code == Some(b'D'))
                    && (!crate::status::tracked_parents(&anchor, &entry.path, |_| Ok(()))?
                        || anchor.lstat(&entry.path)?.is_none())
                {
                    listing.tags.push(b'R');
                    listing.index.push(entry.clone());
                }
                if opts.modified && (code.is_some() || entry.stage != 0) {
                    listing.tags.push(b'C');
                    listing.index.push(entry);
                }
            }
        }
        finish(listing)
    }

    fn recursive_entries(
        &self,
        prefix: &[u8],
        depth: usize,
        out: &mut Vec<IndexEntry>,
    ) -> Result<(), Error> {
        if depth >= 32 {
            return Err(Error::UnsupportedCapability("submodule recursion limit"));
        }
        let mut modules = self
            .submodule_populated()?
            .into_iter()
            .map(|m| (m.path, m.repo))
            .collect::<std::collections::BTreeMap<_, _>>();
        for mut entry in self.index_entries()? {
            if entry.mode == 0o160000
                && entry.stage == 0
                && let Some(child) = modules.remove(&entry.path)
            {
                child.recursive_entries(&[prefix, &entry.path, b"/"].concat(), depth + 1, out)?;
            } else {
                entry.path = [prefix, &entry.path].concat();
                out.push(entry);
            }
        }
        Ok(())
    }

    fn fill_line_endings(
        &self,
        opts: &FileSelection,
        listing: &mut FileListing,
    ) -> Result<(), Error> {
        if !opts.eol {
            return Ok(());
        }
        let anchor = self.worktree_anchor().ok();
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut query = self.metadata_query(true)?;
        let mut attributes = |path: &[u8]| -> Result<Vec<u8>, Error> {
            let values = query.check_attributes(path, &[b"text", b"crlf", b"eol"], false)?;
            Ok(crate::conversion::eol_attributes(
                &values[0].1,
                &values[1].1,
                &values[2].1,
            ))
        };
        let worktree_class = |path: &[u8]| -> Result<&'static str, Error> {
            let Some(anchor) = &anchor else {
                return Ok("");
            };
            match anchor.lstat(path) {
                Ok(Some(meta)) if matches!(meta.kind, crate::fsx::Kind::File { .. }) => {}
                _ => return Ok(""),
            }
            let (mut file, _) = anchor.open_read(path)?;
            let mut stats = TextStats::default();
            let mut buffer = vec![0; 64 * 1024];
            loop {
                let read = std::io::Read::read(&mut file, &mut buffer)?;
                if read == 0 {
                    break;
                }
                stats.feed(&buffer[..read]);
            }
            Ok(stats.class())
        };
        for path in &listing.others {
            let leaf = path.strip_suffix(b"/").unwrap_or(path);
            listing.others_eol.push(LineEndings {
                index: "",
                worktree: if leaf.len() == path.len() {
                    worktree_class(path)?
                } else {
                    ""
                },
                attributes: attributes(path)?,
            });
        }
        for entry in &listing.index {
            let index = if entry.stage == 0 && matches!(entry.mode, 0o100644 | 0o100755) {
                let (kind, data) = objects.read(entry.id)?;
                if kind != ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual: kind,
                    });
                }
                text_class(&data)
            } else {
                ""
            };
            listing.index_eol.push(LineEndings {
                index,
                worktree: if matches!(entry.mode, 0o100644 | 0o100755) {
                    worktree_class(&entry.path)?
                } else {
                    ""
                },
                attributes: attributes(&entry.path)?,
            });
        }
        Ok(())
    }

    pub fn list_tree(
        &self,
        revision: &BStr,
        opts: &TreeSelection,
        paths: &[Vec<u8>],
    ) -> Result<Vec<TreeListing>, Error> {
        let walk = self.list_tree_with_depth(revision, opts, paths, None)?;
        if walk.depth_exceeded {
            return Err(Error::UnsupportedCapability("ls-tree depth limit"));
        }
        Ok(walk.rows)
    }

    pub fn list_tree_with_depth(
        &self,
        revision: &BStr,
        opts: &TreeSelection,
        paths: &[Vec<u8>],
        depth_setting: Option<&[u8]>,
    ) -> Result<TreeWalk, Error> {
        let mut rows = Vec::new();
        let max_depth = match depth_setting.or_else(|| self.config_value("core.maxtreedepth")) {
            None => 2048,
            Some(raw) => store::config::integer(raw)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or(Error::UnsupportedCapability("invalid core.maxTreeDepth"))?
                .max(0) as usize,
        };
        validate_query_paths(paths)?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        crate::write::failpoint("inspect.before-tree-read")?;
        let id = self.inspection_revision(&git, &common, revision)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let hash = self.object_hash();
        let root_id = objects.tree_id(id, hash)?;
        let root = objects.tree(root_id, hash)?;
        let mut guard = crate::bomb_guard::DagTracker::new(
            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
            "ls-tree",
        );
        let mut pending = Vec::new();
        let load = |parent: &[u8],
                    depth: usize,
                    data: &[u8],
                    pending: &mut Vec<_>,
                    guard: &mut crate::bomb_guard::DagTracker,
                    objects: &mut InspectionObjects|
         -> Result<(), Error> {
            let entries = decode_tree(data, hash)?;
            crate::bomb_guard::try_reserve_entries(pending, entries.len(), "ls-tree")?;
            for entry in entries.into_iter().rev() {
                let path = join(parent, entry.name);
                validate_path(&path)?;
                if opts.recursive && entry.mode == TreeMode::Tree {
                    guard.on_tree_edge(root_id, entry.oid.into(), hash, &mut |oid| {
                        let (actual, bytes) = objects.read(oid)?;
                        if actual != ObjectKind::Tree {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Tree,
                                actual,
                            });
                        }
                        Ok(bytes)
                    })?;
                }
                pending.push((path, depth, entry.mode, entry.oid));
            }
            Ok(())
        };
        load(b"", 0, &root, &mut pending, &mut guard, &mut objects)?;
        let mut visits = 0;
        while let Some((path, depth, mode, id)) = pending.pop() {
            visits += 1;
            guard.charge_entries(1)?;
            if visits > u32::MAX as usize {
                return Err(Error::UnsupportedCapability("ls-tree entry limit"));
            }
            let tree = mode == TreeMode::Tree;
            // A gitlink is directory-like for -d and a trailing slash, but
            // its target belongs to a different object database.
            let gitlink = mode == TreeMode::Gitlink;
            let selected = paths.is_empty()
                || paths.iter().any(|spec| {
                    matches_path(spec, &path)
                        || gitlink && spec.strip_suffix(b"/") == Some(path.as_slice())
                });
            let toward_path = tree
                && paths.iter().any(|spec| {
                    spec.strip_prefix(path.as_slice())
                        .is_some_and(|tail| tail.starts_with(b"/"))
                });
            let descend = tree && (toward_path || selected && opts.recursive);
            let recursive_parent = toward_path && opts.recursive && opts.directories_only;
            if (selected || toward_path && opts.include_directories || recursive_parent)
                && if tree {
                    !descend || opts.include_directories || opts.recursive && opts.directories_only
                } else {
                    gitlink || !opts.directories_only
                }
            {
                let kind = match mode {
                    TreeMode::Tree => ObjectKind::Tree,
                    TreeMode::Gitlink => ObjectKind::Commit,
                    TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
                };
                crate::bomb_guard::try_reserve_entries(&mut rows, 1, "ls-tree")?;
                rows.push(TreeListing {
                    path: path.clone(),
                    mode: tree_mode_bits(mode),
                    kind,
                    id: id.into(),
                    size: None,
                });
            }
            if descend {
                if depth >= max_depth {
                    if opts.long {
                        fill_tree_sizes(&mut objects, &mut rows)?;
                    }
                    return Ok(TreeWalk {
                        rows,
                        depth_exceeded: true,
                    });
                }
                let (actual, data) = objects.read(id.into())?;
                if actual != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
                load(
                    &path,
                    depth + 1,
                    &data,
                    &mut pending,
                    &mut guard,
                    &mut objects,
                )?;
            }
        }
        if opts.long {
            fill_tree_sizes(&mut objects, &mut rows)?;
        }
        Ok(TreeWalk {
            rows,
            depth_exceeded: false,
        })
    }
}

/// Probe only the selected leaves. Group large listings by ID for pack
/// index locality, then restore the original traversal order for output.
fn fill_tree_sizes(objects: &mut InspectionObjects, rows: &mut [TreeListing]) -> Result<(), Error> {
    let mut headers = crate::inspection::IdMap::default();
    if rows.len() >= 4096 {
        let mut ids: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == ObjectKind::Blob)
            .map(|row| row.id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        // A missing blob is a per-entry BAD field. Retry unfilled slots
        // individually so the other headers still reach the listing.
        match objects.batch_headers(&ids, &mut headers) {
            Ok(()) | Err(Error::MissingObject(_)) => {}
            Err(error) => return Err(error),
        }
    }
    for row in rows.iter_mut().filter(|row| row.kind == ObjectKind::Blob) {
        let size = match headers.get(&row.id) {
            Some((_, size)) => *size,
            None => match objects.header(row.id) {
                Ok((_, size)) => size,
                Err(Error::MissingObject(_)) => continue,
                Err(error) => return Err(error),
            },
        };
        row.size = Some(
            usize::try_from(size)
                .map_err(|_| Error::UnsupportedCapability("ls-tree object size"))?,
        );
    }
    Ok(())
}

fn cached_tag(entry: &IndexEntry) -> u8 {
    if entry.stage != 0 {
        b'M'
    } else if entry.skip_worktree {
        b'S'
    } else {
        b'H'
    }
}

fn has_tracked_below(entries: &[IndexEntry], directory: &[u8]) -> bool {
    let prefix = [directory, b"/"].concat();
    let start = entries.partition_point(|entry| entry.path.as_slice() < prefix.as_slice());
    entries
        .get(start)
        .is_some_and(|entry| entry.path.starts_with(&prefix))
}

fn parent_of(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&[][..], |end| &path[..end])
}

/// Topmost wholly untracked directories.
fn untracked_directories(entries: &[IndexEntry], walk: &[WalkEntry]) -> Vec<Vec<u8>> {
    let mut result = Vec::new();
    for item in walk {
        if item.kind != crate::fsx::Kind::Dir
            || item.nested
            || has_tracked_below(entries, &item.path)
        {
            continue;
        }
        let parent = parent_of(&item.path);
        if parent.is_empty() || has_tracked_below(entries, parent) {
            result.push(item.path.clone());
        }
    }
    result
}

/// Untracked files that occupy an indexed directory, or that sit inside
/// a directory standing where the index records a file.
fn killed_paths(entries: &[IndexEntry], walk: &[WalkEntry]) -> Vec<Vec<u8>> {
    let tracked = |path: &[u8]| {
        entries
            .binary_search_by(|entry| entry.path.as_slice().cmp(path))
            .is_ok()
    };
    let mut result: Vec<Vec<u8>> = walk
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                crate::fsx::Kind::File { .. } | crate::fsx::Kind::Symlink
            ) && !tracked(&item.path)
                && (has_tracked_below(entries, &item.path) || {
                    let parent = parent_of(&item.path);
                    !parent.is_empty() && tracked(parent)
                })
        })
        .map(|item| item.path.clone())
        .collect();
    result.sort();
    result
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
