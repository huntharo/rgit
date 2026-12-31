//! Command-line adapter for the shared reference format engine used by
//! `for-each-ref`, `branch --format` and `tag --format`.

use std::{ffi::OsString, io::Write};

use clap::Args;
use rgit_core::{
    BStr, Repository,
    ref_format::{Format, Quote, RefQuery, RefSource, SortKey},
};

use crate::{Result, os_bytes};

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct ListOptions {
    #[arg(long)]
    pub(crate) include_root_refs: bool,
    #[arg(long)]
    pub(crate) exclude: Vec<OsString>,
    #[arg(long)]
    pub(crate) start_after: Option<OsString>,
    #[arg(long, short = 's', group = "quote")]
    shell: bool,
    #[arg(long, group = "quote")]
    perl: bool,
    #[arg(long, group = "quote")]
    python: bool,
    #[arg(long, group = "quote")]
    tcl: bool,
}

/// Filters and ordering shared by every reference listing.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct RefFilterArgs {
    #[arg(long)]
    pub(crate) omit_empty: bool,
    /// Only list refs reachable from the commit (default HEAD).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "COMMIT")]
    pub(crate) merged: Vec<OsString>,
    /// Only list refs not reachable from the commit (default HEAD).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "COMMIT")]
    pub(crate) no_merged: Vec<OsString>,
    /// Only list refs that contain the commit (default HEAD).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "COMMIT")]
    pub(crate) contains: Vec<OsString>,
    /// Only list refs that do not contain the commit (default HEAD).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "COMMIT")]
    pub(crate) no_contains: Vec<OsString>,
    /// Only list refs that point at the object, directly or through tags.
    #[arg(long, value_name = "OBJECT")]
    pub(crate) points_at: Vec<OsString>,
    /// Sort key; the last key given is the primary one.
    #[arg(long, allow_hyphen_values = true, value_name = "KEY")]
    pub(crate) sort: Vec<String>,
}

impl RefFilterArgs {
    /// Any option that only the shared engine implements.
    pub(crate) fn needs_engine(&self) -> bool {
        !self.no_contains.is_empty()
            || !self.points_at.is_empty()
            || !self.sort.is_empty()
            || self.merged.len() > 1
            || self.no_merged.len() > 1
            || self.contains.len() > 1
            || !self.merged.is_empty() && !self.no_merged.is_empty()
    }
}

fn revisions(values: &[OsString]) -> Result<Vec<&BStr>> {
    values.iter().map(|value| os_bytes(value)).collect()
}

pub(crate) struct Listing<'a> {
    pub(crate) options: Option<&'a ListOptions>,
    pub(crate) source: RefSource,
    pub(crate) format: &'a str,
    pub(crate) filters: &'a RefFilterArgs,
    pub(crate) ignore_case: bool,
    pub(crate) count: Option<usize>,
    pub(crate) patterns: &'a [Vec<u8>],
    pub(crate) directory: &'a std::path::Path,
    pub(crate) overrides: &'a [OsString],
}

pub(crate) fn run(repo: &Repository, listing: &Listing<'_>, out: &mut impl Write) -> Result<()> {
    let format = Format::parse(listing.format)?;
    let sort = listing
        .filters
        .sort
        .iter()
        .map(|key| SortKey::parse(key))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let defaults = ListOptions::default();
    let options = listing.options.unwrap_or(&defaults);
    let filters = listing.filters;
    let (merged, no_merged, contains, no_contains, points_at) = (
        revisions(&filters.merged)?,
        revisions(&filters.no_merged)?,
        revisions(&filters.contains)?,
        revisions(&filters.no_contains)?,
        revisions(&filters.points_at)?,
    );
    let mut warnings = Vec::new();
    let rows = repo.ref_rows_with_warnings(
        &RefQuery {
            source: listing.source,
            patterns: listing.patterns,
            include_root: options.include_root_refs,
            exclude: &revisions(&options.exclude)?,
            start_after: options
                .start_after
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref),
            quote: if options.shell {
                Some(Quote::Shell)
            } else if options.perl {
                Some(Quote::Perl)
            } else if options.python {
                Some(Quote::Python)
            } else if options.tcl {
                Some(Quote::Tcl)
            } else {
                None
            },
            merged: &merged,
            no_merged: &no_merged,
            contains: &contains,
            no_contains: &no_contains,
            points_at: &points_at,
            ignore_case: listing.ignore_case,
            sort: &sort,
            count: listing.count,
            format: &format,
            config_directory: Some(listing.directory),
            config_overrides: listing.overrides,
        },
        &mut warnings,
    )?;
    for warning in warnings {
        use rgit_core::ref_format::RefWarning;
        let (kind, name) = match warning {
            RefWarning::NonCommit(id, kind) => {
                diagnostic!("error: object {id} is a {kind}, not a commit");
                continue;
            }
            RefWarning::BadName(name) => ("ref with broken name", name),
            RefWarning::Broken(name) => ("broken ref", name),
        };
        diagnostic!("warning: ignoring {kind} {}", BStr::new(&name));
    }
    if !filters.omit_empty {
        out.write_all(rows.as_lines())?;
        out.flush()?;
        return Ok(());
    }
    // Stdout is line buffered. Group adjacent records, including the
    // newline, and propagate errors from the last partial buffer.
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, out);
    for row in rows.iter().filter(|row| !row.is_empty()) {
        out.write_all(row)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(())
}
