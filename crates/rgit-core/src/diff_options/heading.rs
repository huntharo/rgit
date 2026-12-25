//! Function context for ordinary two-sided patch hunks.
//!
//! A path's `diff` attribute names its driver. Repository configuration
//! defines a driver's expressions and overrides a built-in language of the
//! same name.
use std::collections::BTreeMap;

use super::funcname::{self, Builtin};
use crate::{
    Error, IndexEntry, ObjectKind, Repository,
    grep::Pattern,
    inspection::{InspectionObjects, store_corrupt},
    status::DirCache,
    store::attributes::{Attribute, AttributeCache},
};

#[derive(Default)]
pub(crate) struct Headings<'a> {
    source: Option<Source<'a>>,
    textconv: &'a [&'a [u8]],
    drivers: BTreeMap<&'a [u8], Driver<'a>>,
    builtin: Option<Heading>,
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
}

struct Driver<'a> {
    extended: bool,
    spec: &'a [u8],
    compiled: Option<Heading>,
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
    /// Attributes come from the worktree's `.gitattributes` files and
    /// `info/attributes`. A comparison that reads the index passes its
    /// `.gitattributes` rows as `indexed`; they stand in for files missing
    /// from the worktree. A comparison of two trees passes none.
    pub(crate) fn new(
        repo: &'a Repository,
        textconv: &'a [&'a [u8]],
        mut indexed: Vec<IndexEntry>,
    ) -> Self {
        indexed.retain(|entry| entry.stage == 0 && matches!(entry.mode, 0o100644 | 0o100755));
        indexed.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut lookup = Self {
            source: Some(Source {
                repo,
                // Attributes choose only the heading text here. A file that
                // cannot be read must not fail the patch.
                attributes: AttributeCache::lenient(),
                indexed,
                objects: None,
                // Holding directories open can block renames on Windows.
                dirs: repo
                    .inner
                    .worktree_anchor()
                    .filter(|_| cfg!(unix))
                    .map(DirCache::new),
                directory: Vec::new(),
            }),
            textconv,
            ..Self::default()
        };
        for config in std::iter::once(repo.inner.config()).chain(repo.inner.worktree_config()) {
            for entry in config.entries() {
                let Some(name) = entry.subsection.as_deref() else {
                    continue;
                };
                if entry.section.as_ref() != b"diff" {
                    continue;
                }
                let extended = match entry.name.as_slice() {
                    b"xfuncname" => true,
                    b"funcname" => false,
                    _ => continue,
                };
                lookup.drivers.insert(
                    name,
                    Driver {
                        extended,
                        spec: entry.value.as_deref().unwrap_or_default(),
                        compiled: None,
                    },
                );
            }
        }
        lookup
    }

    pub(crate) fn for_path(&mut self, path: &[u8]) -> Result<Option<&Heading>, Error> {
        let Some(name) = self
            .source
            .as_mut()
            .map(|source| source.driver(path))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if self.textconv.contains(&name.as_slice()) {
            return Err(Error::UnsupportedCapability(
                "diff text conversion (use --no-textconv)",
            ));
        }
        let Some(driver) = self.drivers.get_mut(name.as_slice()) else {
            self.builtin = Builtin::named(&name).map(Heading::Builtin);
            return Ok(self.builtin.as_ref());
        };
        // An unused driver's expression must not fail unrelated diffs.
        if driver.compiled.is_none() {
            let mut patterns = Vec::new();
            for line in driver.spec.split(|&b| b == b'\n') {
                let negative = line.starts_with(b"!");
                let raw = line.strip_prefix(b"!").unwrap_or(line);
                let compile = |expr: &[u8]| {
                    if driver.extended {
                        Pattern::extended(expr)
                    } else {
                        Pattern::compile(expr, false, false)
                    }
                };
                let anchored = |end: &[u8]| {
                    if driver.extended {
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
        Ok(driver.compiled.as_ref())
    }
}

impl Source<'_> {
    /// The `diff` attribute's driver name. Each directory's rules are read
    /// once. A path with no rule costs no object or index access.
    fn driver(&mut self, path: &[u8]) -> Result<Option<Vec<u8>>, Error> {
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
        self.query(path)
    }

    fn query(&mut self, path: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let Self {
            repo,
            attributes,
            indexed,
            objects,
            dirs,
            ..
        } = self;
        let held = dirs.as_mut().and_then(|dirs| dirs.get(parent(path)).ok());
        let (mut values, _) =
            attributes.query_with_parent(&repo.inner, path, false, held, |name| {
                let Ok(row) = indexed.binary_search_by(|entry| entry.path.as_slice().cmp(name))
                else {
                    return Ok(None);
                };
                let objects = match objects {
                    Some(objects) => objects,
                    None => objects.insert(InspectionObjects::new(repo, &repo.common_anchor()?)?),
                };
                let (kind, bytes) = objects.read(indexed[row].id)?;
                if kind != ObjectKind::Blob {
                    return Err(store_corrupt("Attributes index entry is not a blob").into());
                }
                Ok(Some(bytes))
            })?;
        Ok(match values.remove(b"diff".as_slice()) {
            Some(Attribute::Value(name)) => Some(name),
            _ => None,
        })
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
