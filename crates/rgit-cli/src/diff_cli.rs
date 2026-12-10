use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

use clap::Args;
use rgit_core::{
    DiffReport, DiffRequest, DiffSource, ObjectId, Repository, SimilarityOptions, diff_no_index,
    diff_options::{ContentDiff, DiffAlgorithm, DiffFilter, Whitespace, WhitespaceError},
    diff_plumbing::RawDiff,
    log_show::HistoryDiff,
    store::HashKind,
};

use crate::{
    Result, investigation, os_bytes, pretty, rename_threshold, write_entry_path, write_quoted_path,
};

#[derive(Args)]
#[group(skip)]
pub(crate) struct SimilarityArgs {
    #[arg(long, num_args = 0..=1, default_missing_value = "50%", require_equals = true, overrides_with = "find_copies")]
    find_copies: Option<String>,
    #[arg(long)]
    find_copies_harder: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "/", require_equals = true, overrides_with = "break_rewrites")]
    break_rewrites: Option<String>,
}

impl SimilarityArgs {
    pub(crate) fn options(&self) -> Result<SimilarityOptions> {
        let rewrites = self
            .break_rewrites
            .as_deref()
            .map(|spec| -> Result<_> {
                let (source, patch) = spec.split_once('/').unwrap_or((spec, ""));
                let threshold = |value: &str, default| {
                    if value.is_empty() {
                        Ok(default)
                    } else {
                        rename_threshold(value)
                    }
                };
                Ok((threshold(source, 50)?, threshold(patch, 60)?))
            })
            .transpose()?;
        Ok(SimilarityOptions {
            copies: self
                .find_copies
                .as_deref()
                .map(rename_threshold)
                .transpose()?,
            copies_harder: self.find_copies_harder,
            rewrites,
        })
    }
}

#[derive(Args)]
#[group(skip)]
pub(crate) struct DiffArgs {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long, alias = "staged", conflicts_with = "no_index")]
    cached: bool,
    #[arg(long, group = "diff_exclusive")]
    name_only: bool,
    #[arg(long, group = "diff_exclusive")]
    name_status: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(long)]
    exit_code: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(short = 'M', long, num_args = 0..=1, default_missing_value = "50%", require_equals = true, overrides_with = "no_renames")]
    find_renames: Option<String>,
    #[command(flatten)]
    similarity: SimilarityArgs,
    #[arg(long, conflicts_with = "diff_exclusive")]
    stat: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    numstat: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    shortstat: bool,
    #[arg(long, conflicts_with = "diff_exclusive")]
    raw: bool,
    #[arg(long)]
    abbrev: Option<usize>,
    #[arg(long)]
    full_index: bool,
    #[arg(long)]
    binary: bool,
    #[arg(long, overrides_with_all = ["patience", "histogram", "minimal"])]
    diff_algorithm: Option<String>,
    #[arg(long, overrides_with_all = ["diff_algorithm", "histogram", "minimal"])]
    patience: bool,
    #[arg(long, overrides_with_all = ["diff_algorithm", "patience", "minimal"])]
    histogram: bool,
    #[arg(long, overrides_with_all = ["diff_algorithm", "patience", "histogram"])]
    minimal: bool,
    #[arg(short = 'U', long, num_args = 0..=1, default_missing_value = "3", require_equals = true)]
    unified: Option<usize>,
    #[arg(short = 'w', long)]
    ignore_all_space: bool,
    #[arg(short = 'b', long)]
    ignore_space_change: bool,
    #[arg(long)]
    ignore_blank_lines: bool,
    #[arg(long)]
    diff_filter: Option<String>,
    #[arg(long, group = "diff_exclusive")]
    check: bool,
    #[arg(long)]
    no_index: bool,
    #[arg(long)]
    no_ext_diff: bool,
    #[arg(long)]
    no_textconv: bool,
    #[arg(num_args = 0..=2)]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

impl DiffArgs {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
    ) -> Result<u8> {
        let filter = DiffFilter::parse(self.diff_filter.as_deref().unwrap_or_default())?;
        let style = if self.quiet || self.check {
            HistoryDiff::None
        } else if self.stat || self.numstat || self.shortstat {
            HistoryDiff::Stat
        } else if self.name_only || self.name_status || self.raw {
            HistoryDiff::None
        } else {
            HistoryDiff::Patch
        };
        let whitespace = if self.ignore_all_space {
            Whitespace::All
        } else if self.ignore_space_change {
            Whitespace::Change
        } else {
            Whitespace::Exact
        };
        let request = DiffRequest {
            style,
            renames: if self.no_renames {
                None
            } else {
                self.find_renames
                    .as_deref()
                    .map(rename_threshold)
                    .transpose()?
                    .or(self.no_index.then_some(50))
            },
            similarity: if self.no_renames {
                SimilarityOptions {
                    rewrites: self.similarity.options()?.rewrites,
                    ..SimilarityOptions::default()
                }
            } else {
                self.similarity.options()?
            },
            content: ContentDiff {
                context: self.unified.unwrap_or(3),
                whitespace,
                ignore_blank_lines: self.ignore_blank_lines,
                binary: self.binary,
                algorithm: if self.patience {
                    Some(DiffAlgorithm::Patience)
                } else if self.histogram {
                    Some(DiffAlgorithm::Histogram)
                } else if self.minimal {
                    Some(DiffAlgorithm::Minimal)
                } else {
                    self.diff_algorithm
                        .as_ref()
                        .map(|name| DiffAlgorithm::parse(name.as_bytes()))
                        .transpose()?
                },
                abbreviation: if self.full_index || self.binary {
                    None
                } else {
                    Some(self.abbrev.unwrap_or(7))
                },
            },
            filter: &filter,
            raw: self.raw || self.no_index && self.name_status,
            check: self.check && !self.quiet,
        };
        let repo = if self.no_index {
            crate::external_git::discover(directory)?
        } else {
            Some(Repository::discover_history(directory)?)
        };
        let (report, hash) = if self.no_index {
            let inputs = self.revisions.iter().chain(&self.paths).collect::<Vec<_>>();
            let [left, right] = inputs.as_slice() else {
                return Err("diff --no-index requires two paths".into());
            };
            match diff_no_index(directory, Path::new(left), Path::new(right), &request) {
                Ok(report) => (report, HashKind::Sha1),
                Err(rgit_core::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                    eprintln!("error: {err}");
                    return Ok(1);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            let repo = repo.as_ref().ok_or("diff requires a repository")?;
            let source = match (self.cached, self.revisions.as_slice()) {
                (false, []) => DiffSource::IndexToWorktree,
                (true, []) => DiffSource::HeadToIndex,
                (true, [rev]) => DiffSource::TreeToIndex(os_bytes(rev)?),
                (false, [rev]) => DiffSource::TreeToWorktree(os_bytes(rev)?),
                (false, [left, right]) => DiffSource::Trees(os_bytes(left)?, os_bytes(right)?),
                _ => return Err("diff --cached accepts at most one revision".into()),
            };
            let paths = investigation::paths(repo, directory, &self.paths)?;
            (
                repo.diff_report(source, &paths, &request)?,
                repo.object_hash(),
            )
        };
        for (path, reason) in &report.conversion_warnings {
            crate::line_ending_warning(path, reason);
        }
        if !self.quiet {
            let color = !report.diff.patch.is_empty()
                && !self.nul
                && self
                    .color
                    .mode(b"diff", directory, repo.as_ref(), overrides)?
                    .enabled();
            self.print(&report, hash, out, color)?;
        }
        out.flush()?;
        Ok(
            u8::from((self.quiet || self.exit_code || self.no_index) && report.different)
                | if self.check && !report.issues.is_empty() {
                    2
                } else {
                    0
                },
        )
    }

    fn print(
        &self,
        report: &DiffReport,
        hash: HashKind,
        out: &mut impl Write,
        color: bool,
    ) -> Result<()> {
        if self.check {
            return print_issues(out, report);
        }
        if self.name_only || self.name_status && !self.no_index {
            for entry in &report.entries {
                if self.name_status {
                    status(
                        out,
                        entry.code,
                        entry
                            .rename
                            .as_ref()
                            .map(|rename| rename.score)
                            .or(entry.dissimilarity),
                        self.nul,
                    )?;
                    if let Some(rename) = &entry.rename {
                        path_field(out, &rename.from, self.nul)?;
                    }
                }
                write_entry_path(out, &entry.path, self.nul, false)?;
            }
        }
        for row in &report.raw {
            if self.raw {
                let endpoint = |pair: Option<rgit_core::diff_plumbing::DiffEndpoint>| {
                    pair.map_or((0, ObjectId::null(hash)), |version| {
                        (version.mode, version.id)
                    })
                };
                let ((old_mode, old), (new_mode, new)) = (endpoint(row.old), endpoint(row.new));
                let (old, new) = (old.to_string(), new.to_string());
                let width = self.abbrev.unwrap_or(7).clamp(4, old.len());
                write!(
                    out,
                    ":{old_mode:06o} {new_mode:06o} {} {} ",
                    &old[..width],
                    &new[..width]
                )?;
            }
            if self.raw || self.name_status && self.no_index {
                status(out, row.status, row.similarity, self.nul)?;
                if (!self.no_index || matches!(row.status, b'R' | b'C'))
                    && let Some(from) = &row.from
                {
                    path_field(out, from, self.nul)?;
                }
                write_entry_path(out, &row.path, self.nul, false)?;
            }
        }
        if self.numstat {
            for row in &report.raw {
                self.print_numstat(row, out)?;
            }
        }
        if self.stat || (!self.shortstat && !self.numstat) {
            pretty::diff_colored(out, &report.diff, color)?;
        }
        if self.shortstat {
            pretty::shortstat(out, &report.diff.stats)?;
        }
        Ok(())
    }

    fn print_numstat(&self, row: &RawDiff, out: &mut impl Write) -> Result<()> {
        let Some(stat) = &row.stat else { return Ok(()) };
        pretty::numstat_counts(out, stat)?;
        if self.nul
            && let Some(other) = &row.from
        {
            out.write_all(b"\0")?;
            let (old, new) = if self.no_index && matches!(row.status, b'M' | b'D' | b'T') {
                (&row.path, other)
            } else {
                (other, &row.path)
            };
            write_entry_path(out, old, true, false)?;
            write_entry_path(out, new, true, false)?;
        } else {
            write_entry_path(out, &stat.path, self.nul, false)?;
        }
        Ok(())
    }
}

fn status(out: &mut impl Write, code: u8, score: Option<u8>, nul: bool) -> Result<()> {
    out.write_all(&[code])?;
    if let Some(score) = score {
        write!(out, "{score:03}")?;
    }
    out.write_all(&[if nul { 0 } else { b'\t' }])?;
    Ok(())
}

fn path_field(out: &mut impl Write, path: &[u8], nul: bool) -> Result<()> {
    write_quoted_path(out, path, nul, false)?;
    out.write_all(&[if nul { 0 } else { b'\t' }])?;
    Ok(())
}

fn print_issues(out: &mut impl Write, report: &DiffReport) -> Result<()> {
    for issues in &report.issues {
        for line in &issues.lines {
            if line.errors.contains(&WhitespaceError::Conflict) {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(b"leftover conflict marker\n")?;
            }
            let trailing = line.errors.contains(&WhitespaceError::Trailing);
            let indent = line.errors.contains(&WhitespaceError::Indent);
            if trailing || indent {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(match (trailing, indent) {
                    (true, true) => b"trailing whitespace, space before tab in indent.\n",
                    (true, false) => b"trailing whitespace.\n",
                    (false, _) => b"space before tab in indent.\n",
                })?;
                out.write_all(b"+")?;
                out.write_all(&line.content)?;
                out.write_all(b"\n")?;
            }
            if line.errors.contains(&WhitespaceError::BlankEof) {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(b"new blank line at EOF.\n")?;
            }
        }
    }
    Ok(())
}

fn issue_prefix(out: &mut impl Write, path: &[u8], number: usize) -> Result<()> {
    write_quoted_path(out, path, false, false)?;
    write!(out, ":{number}: ")?;
    Ok(())
}
