//! Function context and `diff` attributes for ordinary two-sided patches.
//!
//! A path's `diff` attribute chooses whether it is forced binary/text or
//! names a diff driver. Repository and caller configuration define a driver's
//! expressions and binary flag and override a built-in language of the same
//! name. Explicit `--attr-source` / `GIT_ATTR_SOURCE` or `attr.tree` select a
//! tree-ish whose `.gitattributes` blobs stand in for worktree and index files
//! while keeping `info/attributes` and `core.attributesFile` precedence.
use std::collections::BTreeMap;

use rgit_kernel::tree::TreeMode;

use super::funcname::{self, Builtin};
use crate::{
    BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository,
    grep::Pattern,
    inspection::{InspectionObjects, decode_tree, store_corrupt},
    status::DirCache,
    store::{
        HashKind,
        attributes::{Attribute, AttributeCache},
        config::Entry as ConfigEntry,
        config_stack::Setting,
        discover::Selection,
    },
};

#[derive(Default)]
pub(crate) struct Headings<'a> {
    source: Option<Source<'a>>,
    textconv: &'a [&'a [u8]],
    drivers: BTreeMap<Vec<u8>, Driver>,
    builtin: Option<Heading>,
    /// True when hunk headings (funcname/xfuncname/built-in) are needed.
    /// False when only binary overrides are needed (e.g., `--stat`).
    headings: bool,
}

/// Per-path `diff` attribute resolution returned by [`Headings::for_path`].
#[derive(Default)]
pub(crate) struct PathDiffAttributes<'a> {
    pub(crate) heading: Option<&'a Heading>,
    pub(crate) binary: Option<bool>,
    /// True when an active `--attr-source` / `GIT_ATTR_SOURCE` / `attr.tree`
    /// supplied the path's attributes, superseding worktree/index snapshots.
    pub(crate) from_tree: bool,
}

/// Where a path's `diff` attribute comes from.
struct Source<'a> {
    repo: &'a Repository,
    attributes: AttributeCache,
    /// Stage-zero `.gitattributes` rows of the compared index, by path.
    indexed: Vec<IndexEntry>,
    objects: Option<InspectionObjects>,
    /// Held ancestors of the last path, so that each directory's rules
    /// cost one open instead of a walk from the root.
    dirs: Option<DirCache<'a>>,
    directory: Vec<u8>,
    /// Pending or resolved tree-source override (`--attr-source`,
    /// `GIT_ATTR_SOURCE`, or `attr.tree`). Resolved lazily on first path query
    /// so comparisons that never inspect content (e.g. `--name-only` or empty
    /// diffs) match C Git by avoiding unnecessary revision resolution.
    attr_tree: AttrTreeState,
}

enum AttrTreeState {
    Unresolved {
        explicit: Option<Vec<u8>>,
        configured: Option<Vec<u8>>,
    },
    Default,
    /// Active tree-source. `None` represents a valid non-tree object (such as
    /// a blob OID), which C Git treats as an empty attribute tree rather than
    /// falling back to the worktree or index.
    Active(Option<TreeAttributes>),
}

/// Ancestor-stack `.gitattributes` reader over one tree object.
///
/// Only traverses ancestor directories along each queried path (`O(depth)` per
/// unique directory) and ignores non-regular entries (symlinks, subtrees,
/// gitlinks) to match C Git safely.
struct TreeAttributes {
    root: ObjectId,
    root_bytes: Option<Vec<u8>>,
    stack: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

struct Driver {
    funcname: Option<(bool, Vec<u8>)>,
    compiled: Option<Heading>,
    binary: Option<bool>,
}

pub(crate) enum Heading {
    Rules(Vec<Rule>),
    Builtin(Builtin),
}

pub(crate) struct Rule {
    negative: bool,
    search: Pattern,
    prefix: Option<Pattern>,
    exact: Option<Pattern>,
}

impl<'a> Headings<'a> {
    /// Attributes come from `info/attributes`, `.gitattributes` files, and
    /// `core.attributesFile`. Without an active `--attr-source` /
    /// `GIT_ATTR_SOURCE` / `attr.tree`, worktree `.gitattributes` files are
    /// read (with `indexed` rows standing in for missing files only when the
    /// diff reads the index), and bare repositories consult `info/attributes`
    /// and `core.attributesFile` (matching C Git 2.46+ / 2.56.0).
    pub(crate) fn new(
        repo: &'a Repository,
        textconv: &'a [&'a [u8]],
        config_settings: Option<&'a [Setting]>,
        mut indexed: Vec<IndexEntry>,
        headings: bool,
    ) -> Self {
        indexed.retain(|entry| entry.stage == 0 && matches!(entry.mode, 0o100644 | 0o100755));
        indexed.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut attributes = AttributeCache::lenient();
        let mut attr_tree_cfg: Option<Vec<u8>> = None;
        let mut drivers = BTreeMap::<Vec<u8>, Driver>::new();

        let mut apply_driver = |entry: &ConfigEntry| {
            let Some(name) = entry.subsection.as_deref() else {
                return;
            };
            if entry.section.as_ref() != b"diff" {
                return;
            }
            match entry.name.as_slice() {
                b"xfuncname" | b"funcname" => {
                    let extended = entry.name.as_slice() == b"xfuncname";
                    let spec = entry.value.as_deref().unwrap_or_default().to_vec();
                    let driver = drivers.entry(name.to_vec()).or_insert(Driver {
                        funcname: None,
                        compiled: None,
                        binary: None,
                    });
                    driver.funcname = Some((extended, spec));
                    driver.compiled = None;
                }
                b"binary" => {
                    if let Ok(value) = entry.boolean() {
                        let driver = drivers.entry(name.to_vec()).or_insert(Driver {
                            funcname: None,
                            compiled: None,
                            binary: None,
                        });
                        driver.binary = Some(value);
                    }
                }
                _ => {}
            }
        };

        if let Some(settings) = config_settings {
            let mut ignore_case = None;
            let mut attributes_file: Option<&Setting> = None;
            for setting in settings {
                let entry = &setting.entry;
                if entry.subsection.is_none() {
                    if entry.section.as_ref() == b"core" && entry.name == b"ignorecase" {
                        if let Ok(value) = entry.boolean() {
                            ignore_case = Some(value);
                        }
                    } else if entry.section.as_ref() == b"core" && entry.name == b"attributesfile" {
                        attributes_file = Some(setting);
                    } else if entry.section.as_ref() == b"attr" && entry.name == b"tree" {
                        attr_tree_cfg = entry.value.clone();
                    }
                } else {
                    apply_driver(entry);
                }
            }
            attributes.ignore_case = ignore_case;
            let _ = attributes.configure(&repo.inner, attributes_file);
        } else {
            let overrides = crate::config_overrides();
            let mut ignore_case = None;
            let mut attributes_file: Option<(ConfigEntry, bool)> = None;
            let scopes = [
                (false, Some(repo.inner.config())),
                (false, repo.inner.worktree_config()),
                (true, overrides.as_deref()),
            ];
            for (protected, config) in scopes {
                let Some(config) = config else {
                    continue;
                };
                for entry in config.entries() {
                    if entry.subsection.is_none() {
                        if entry.section.as_ref() == b"core" && entry.name == b"ignorecase" {
                            if let Ok(value) = entry.boolean() {
                                ignore_case = Some(value);
                            }
                        } else if entry.section.as_ref() == b"core"
                            && entry.name == b"attributesfile"
                        {
                            attributes_file = Some((entry.clone(), protected));
                        } else if entry.section.as_ref() == b"attr" && entry.name == b"tree" {
                            attr_tree_cfg = entry.value.clone();
                        }
                    } else {
                        apply_driver(entry);
                    }
                }
            }
            attributes.ignore_case = ignore_case;
            if let Some((entry, protected)) = attributes_file.as_ref() {
                let _ = attributes.configure_entry(&repo.inner, entry, *protected);
            }
        }

        let explicit = Selection::explicit_attr_source().or_else(|| {
            crate::environment::var_os("GIT_ATTR_SOURCE").map(|value| os_string_bytes(&value))
        });

        Self {
            source: Some(Source {
                repo,
                attributes,
                indexed,
                objects: None,
                // Holding directories open can block renames on Windows.
                dirs: repo
                    .inner
                    .worktree_anchor()
                    .filter(|_| cfg!(unix))
                    .map(DirCache::new),
                directory: Vec::new(),
                attr_tree: AttrTreeState::Unresolved {
                    explicit,
                    configured: attr_tree_cfg,
                },
            }),
            textconv,
            drivers,
            builtin: None,
            headings,
        }
    }

    pub(crate) fn for_path(&mut self, path: &[u8]) -> Result<PathDiffAttributes<'_>, Error> {
        let Some(source) = self.source.as_mut() else {
            return Ok(PathDiffAttributes::default());
        };
        let (attr, from_tree) = source.diff_attribute(path)?;
        let Some(attr) = attr else {
            return Ok(PathDiffAttributes {
                heading: None,
                binary: None,
                from_tree,
            });
        };
        let name = match attr {
            Attribute::Set => {
                return Ok(PathDiffAttributes {
                    heading: None,
                    binary: Some(false),
                    from_tree,
                });
            }
            Attribute::Unset => {
                return Ok(PathDiffAttributes {
                    heading: None,
                    binary: Some(true),
                    from_tree,
                });
            }
            Attribute::Unspecified => {
                return Ok(PathDiffAttributes {
                    heading: None,
                    binary: None,
                    from_tree,
                });
            }
            Attribute::Value(name) => name,
        };
        if self.headings && self.textconv.contains(&name.as_slice()) {
            return Err(Error::UnsupportedCapability(
                "diff text conversion (use --no-textconv)",
            ));
        }
        let binary = self
            .drivers
            .get(name.as_slice())
            .and_then(|driver| driver.binary);
        if !self.headings {
            return Ok(PathDiffAttributes {
                heading: None,
                binary,
                from_tree,
            });
        }
        let Some(driver) = self
            .drivers
            .get_mut(name.as_slice())
            .filter(|driver| driver.funcname.is_some())
        else {
            self.builtin = Builtin::named(&name).map(Heading::Builtin);
            return Ok(PathDiffAttributes {
                heading: self.builtin.as_ref(),
                binary,
                from_tree,
            });
        };
        // An unused driver's expression must not fail unrelated diffs.
        if driver.compiled.is_none()
            && let Some((extended, spec)) = driver.funcname.as_ref()
        {
            let mut patterns = Vec::new();
            for line in spec.split(|&b| b == b'\n') {
                let negative = line.starts_with(b"!");
                let raw = line.strip_prefix(b"!").unwrap_or(line);
                let compile = |expr: &[u8]| {
                    if *extended {
                        Pattern::extended(expr)
                    } else {
                        Pattern::compile(expr, false, false)
                    }
                };
                let anchored = |end: &[u8]| {
                    if *extended {
                        compile(&[b"^(".as_slice(), raw, b")", end].concat())
                    } else {
                        compile(
                            &[b"^".as_slice(), raw.strip_prefix(b"^").unwrap_or(raw), end].concat(),
                        )
                    }
                };
                patterns.push(Rule {
                    negative,
                    search: compile(raw)?,
                    prefix: (!negative && !raw.starts_with(b"^"))
                        .then(|| anchored(b""))
                        .transpose()?,
                    exact: (!negative && !raw.ends_with(b"$"))
                        .then(|| anchored(b"$"))
                        .transpose()?,
                });
            }
            if patterns.last().is_some_and(|rule| rule.negative) {
                return Err(Error::UnsupportedCapability(
                    "negative final diff function pattern",
                ));
            }
            driver.compiled = Some(Heading::Rules(patterns));
        }
        Ok(PathDiffAttributes {
            heading: driver.compiled.as_ref(),
            binary,
            from_tree,
        })
    }
}

impl Source<'_> {
    fn resolve_attr_tree(&mut self) -> Result<bool, Error> {
        if !matches!(self.attr_tree, AttrTreeState::Unresolved { .. }) {
            return Ok(matches!(self.attr_tree, AttrTreeState::Active(_)));
        }
        let AttrTreeState::Unresolved {
            explicit,
            configured,
        } = std::mem::replace(&mut self.attr_tree, AttrTreeState::Default)
        else {
            unreachable!();
        };
        if let Some(revision) = explicit {
            if revision.is_empty() {
                return Err(store_corrupt("bad --attr-source or GIT_ATTR_SOURCE"));
            }
            let git = self.repo.git_dir_anchor()?;
            let common = self.repo.common_anchor()?;
            let id = self
                .repo
                .inspection_revision(&git, &common, BStr::new(&revision))
                .map_err(|_| store_corrupt("bad --attr-source or GIT_ATTR_SOURCE"))?;
            let objects = match &mut self.objects {
                Some(objects) => objects,
                None => self
                    .objects
                    .insert(InspectionObjects::new(self.repo, &common)?),
            };
            let tree = match objects.tree_id(id, self.repo.object_hash()) {
                Ok(tree) => Some(TreeAttributes::new(tree)),
                Err(Error::UnexpectedKind { .. }) => None,
                Err(error) => return Err(error),
            };
            self.attributes.index_only = true;
            self.dirs = None;
            self.attr_tree = AttrTreeState::Active(tree);
        } else if let Some(revision) = configured.filter(|rev| !rev.is_empty()) {
            let git = self.repo.git_dir_anchor()?;
            let common = self.repo.common_anchor()?;
            if let Ok(id) = self
                .repo
                .inspection_revision(&git, &common, BStr::new(&revision))
            {
                let objects = match &mut self.objects {
                    Some(objects) => objects,
                    None => self
                        .objects
                        .insert(InspectionObjects::new(self.repo, &common)?),
                };
                match objects.tree_id(id, self.repo.object_hash()) {
                    Ok(tree) => {
                        self.attributes.index_only = true;
                        self.dirs = None;
                        self.attr_tree = AttrTreeState::Active(Some(TreeAttributes::new(tree)));
                    }
                    Err(Error::UnexpectedKind { .. }) => {
                        self.attributes.index_only = true;
                        self.dirs = None;
                        self.attr_tree = AttrTreeState::Active(None);
                    }
                    Err(_) => {}
                }
            }
        }
        Ok(matches!(self.attr_tree, AttrTreeState::Active(_)))
    }

    /// The `diff` attribute for `path`. Each directory's rules are read once.
    /// A path with no rule costs no object or index access.
    fn diff_attribute(&mut self, path: &[u8]) -> Result<(Option<Attribute>, bool), Error> {
        let from_tree = self.resolve_attr_tree()?;
        let directory = parent(path);
        if self.dirs.is_some() && directory != self.directory.as_slice() {
            // Load each new ancestor's rules through its held parent.
            let shared = boundaries(directory)
                .take_while(|&end| {
                    self.directory.starts_with(&directory[..end])
                        && matches!(self.directory.get(end), None | Some(b'/'))
                })
                .last()
                .unwrap_or(0);
            for end in boundaries(directory).filter(|&end| end > shared) {
                self.query(&directory[..end])?;
            }
            self.directory = directory.to_vec();
        }
        Ok((self.query(path)?, from_tree))
    }

    fn query(&mut self, path: &[u8]) -> Result<Option<Attribute>, Error> {
        let Self {
            repo,
            attributes,
            indexed,
            objects,
            dirs,
            attr_tree,
            ..
        } = self;
        let held = dirs.as_mut().and_then(|dirs| dirs.get(parent(path)).ok());
        let (mut values, _) = attributes.query_with_parent(
            &repo.inner,
            path,
            false,
            held,
            |name| match attr_tree {
                AttrTreeState::Active(Some(tree)) => {
                    let objects = match objects {
                        Some(objects) => objects,
                        None => {
                            objects.insert(InspectionObjects::new(repo, &repo.common_anchor()?)?)
                        }
                    };
                    Ok(tree.read_gitattributes(objects, name)?)
                }
                AttrTreeState::Active(None) => Ok(None),
                AttrTreeState::Default | AttrTreeState::Unresolved { .. } => {
                    let Ok(row) = indexed.binary_search_by(|entry| entry.path.as_slice().cmp(name))
                    else {
                        return Ok(None);
                    };
                    let objects = match objects {
                        Some(objects) => objects,
                        None => {
                            objects.insert(InspectionObjects::new(repo, &repo.common_anchor()?)?)
                        }
                    };
                    let (kind, bytes) = objects.read(indexed[row].id)?;
                    if kind != ObjectKind::Blob {
                        return Err(store_corrupt("Attributes index entry is not a blob").into());
                    }
                    Ok(Some(bytes))
                }
            },
        )?;
        Ok(values.remove(b"diff".as_slice()))
    }
}

impl TreeAttributes {
    fn new(root: ObjectId) -> Self {
        Self {
            root,
            root_bytes: None,
            stack: Vec::new(),
        }
    }

    fn read_gitattributes(
        &mut self,
        objects: &mut InspectionObjects,
        name: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let Some(components) = attr_dir_components(name) else {
            return Ok(None);
        };
        let hash = self.root.kind();
        if self.root_bytes.is_none() {
            let (kind, bytes) = objects.read(self.root)?;
            if kind != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: kind,
                });
            }
            self.root_bytes = Some(bytes);
        }
        let shared = self
            .stack
            .iter()
            .zip(components.iter())
            .take_while(|((have, _), want)| have.as_slice() == **want)
            .count();
        self.stack.truncate(shared);
        for &component in &components[shared..] {
            let parent_bytes = if self.stack.is_empty() {
                self.root_bytes.as_deref()
            } else {
                self.stack.last().and_then(|(_, bytes)| bytes.as_deref())
            };
            let next = match parent_bytes {
                Some(bytes) => match find_entry_in_tree(bytes, hash, component)? {
                    Some((TreeMode::Tree, subtree_id)) => {
                        let (kind, subtree_bytes) = objects.read(subtree_id)?;
                        if kind != ObjectKind::Tree {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Tree,
                                actual: kind,
                            });
                        }
                        Some(subtree_bytes)
                    }
                    _ => None,
                },
                None => None,
            };
            self.stack.push((component.to_vec(), next));
        }
        let target_bytes = if components.is_empty() {
            self.root_bytes.as_deref()
        } else {
            self.stack.last().and_then(|(_, bytes)| bytes.as_deref())
        };
        let Some(dir_bytes) = target_bytes else {
            return Ok(None);
        };
        // Ignore symlinks, directories, and gitlinks named `.gitattributes`.
        let Some((TreeMode::File | TreeMode::Executable, blob_id)) =
            find_entry_in_tree(dir_bytes, hash, b".gitattributes")?
        else {
            return Ok(None);
        };
        let (kind, bytes) = objects.read(blob_id)?;
        if kind != ObjectKind::Blob {
            return Err(store_corrupt("Attributes tree entry is not a blob"));
        }
        Ok(Some(bytes))
    }
}

fn attr_dir_components(name: &[u8]) -> Option<Vec<&[u8]>> {
    let prefix = name.strip_suffix(b".gitattributes")?;
    if prefix.is_empty() {
        return Some(Vec::new());
    }
    let dir = prefix.strip_suffix(b"/")?;
    Some(dir.split(|&b| b == b'/').collect())
}

fn find_entry_in_tree(
    data: &[u8],
    hash: HashKind,
    target: &[u8],
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    Ok(decode_tree(data, hash)?
        .into_iter()
        .find(|entry| entry.name == target)
        .map(|entry| (entry.mode, entry.oid.into())))
}

fn os_string_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        // Unrepresentable UTF-16 fails revision resolution cleanly as an invalid
        // `--attr-source` / `GIT_ATTR_SOURCE` value.
        value.as_encoded_bytes().to_vec()
    }
}

/// The directory part of `path`, without its trailing slash.
fn parent(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
    &path[..end]
}

/// The end of each leading directory in `directory`, shallowest first.
fn boundaries(directory: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let ends = directory
        .iter()
        .enumerate()
        .filter_map(|(at, &byte)| (byte == b'/').then_some(at));
    ends.chain((!directory.is_empty()).then_some(directory.len()))
}

impl Heading {
    pub(crate) fn select<'a>(
        &self,
        line: &'a [u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<Option<&'a [u8]>, Error> {
        let line = funcname::body(line);
        let rules = match self {
            Self::Builtin(language) => return Ok(language.select(line)),
            Self::Rules(rules) => rules,
        };
        for rule in rules {
            if !rule.search.matches(line, states, budget)? {
                continue;
            }
            if rule.negative {
                return Ok(None);
            }
            // The grep API answers membership. Anchor only matching lines
            // to recover the leftmost, longest span under the same budget.
            let mut span = line;
            if let Some(prefix) = &rule.prefix {
                while !span.is_empty() && !prefix.matches(span, states, budget)? {
                    span = &span[1..];
                }
            }
            if let Some(exact) = &rule.exact {
                while !span.is_empty() && !exact.matches(span, states, budget)? {
                    span = &span[..span.len() - 1];
                }
            }
            return Ok(Some(span));
        }
        Ok(None)
    }
}
