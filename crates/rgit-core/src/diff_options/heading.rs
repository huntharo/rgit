//! Repository-local function context for ordinary two-sided patch hunks.
use std::collections::BTreeMap;

use crate::{
    Error, Repository, check_meta::MetadataQuery, grep::Pattern, store::attributes::Attribute,
};

#[derive(Default)]
pub(crate) struct Headings<'a> {
    query: Option<MetadataQuery<'a>>,
    textconv: &'a [&'a [u8]],
    drivers: BTreeMap<&'a [u8], Driver<'a>>,
}

struct Driver<'a> {
    extended: bool,
    spec: &'a [u8],
    compiled: Option<Heading>,
}

pub(crate) struct Heading(Vec<Rule>);

struct Rule {
    negative: bool,
    search: Pattern,
    prefix: Option<Pattern>,
    exact: Option<Pattern>,
}

impl<'a> Headings<'a> {
    pub(crate) fn new(repo: &'a Repository, textconv: &'a [&'a [u8]]) -> Result<Self, Error> {
        let mut lookup = Self {
            textconv,
            ..Self::default()
        };
        // Avoid loading a second index on the ordinary patch path.
        if repo.work_dir().is_none() {
            return Ok(lookup);
        }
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
        if !lookup.drivers.is_empty() || !textconv.is_empty() {
            lookup.query = Some(repo.metadata_query(true)?);
        }
        Ok(lookup)
    }

    pub(crate) fn for_path(&mut self, path: &[u8]) -> Result<Option<&Heading>, Error> {
        let Some(query) = &mut self.query else {
            return Ok(None);
        };
        let Some((_, Attribute::Value(name))) =
            query.check_attributes(path, &[b"diff"], false)?.pop()
        else {
            return Ok(None);
        };
        if self.textconv.contains(&name.as_slice()) {
            return Err(Error::UnsupportedCapability(
                "diff text conversion (use --no-textconv)",
            ));
        }
        let Some(driver) = self.drivers.get_mut(name.as_slice()) else {
            return Ok(None);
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
            driver.compiled = Some(Heading(patterns));
        }
        Ok(driver.compiled.as_ref())
    }
}

impl Heading {
    pub(crate) fn select<'a>(
        &self,
        line: &'a [u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<Option<&'a [u8]>, Error> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        for rule in &self.0 {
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
