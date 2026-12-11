use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

use clap::Args;
use rgit_core::{
    BStr, DiffReport, DiffRequest, DiffSource, ObjectId, Repository, SimilarityOptions,
    diff_no_index,
    diff_options::{
        ContentDiff, DiffAlgorithm, DiffFilter, Whitespace, WhitespaceError, WhitespaceRules,
        moved::ColorMoved,
    },
    diff_plumbing::RawDiff,
    log_show::HistoryDiff,
    store::HashKind,
    submodule::{IgnoreSubmodules, SubmoduleFormat},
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
    output: DiffOutput,
    #[command(flatten)]
    content: DiffContent,
    #[arg(long, alias = "staged", conflicts_with = "no_index")]
    cached: bool,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(short = 'M', long, num_args = 0..=1, default_missing_value = "50%", require_equals = true, overrides_with = "no_renames")]
    find_renames: Option<String>,
    #[command(flatten)]
    similarity: SimilarityArgs,
    #[arg(long)]
    diff_filter: Option<String>,
    #[arg(long)]
    no_index: bool,
    #[command(flatten)]
    drivers: DiffDrivers,
    #[command(flatten)]
    merges: CombinedArgs,
    #[arg(num_args = 0..=33)]
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

// Flattened groups keep each generated clap builder frame small: x86_64
// debug frames grow by several KiB per argument, and the parser stack tests
// run on 256 KiB threads.
#[derive(Args)]
#[group(skip)]
struct DiffDrivers {
    #[arg(long)]
    no_ext_diff: bool,
    #[arg(long)]
    no_textconv: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "log", require_equals = true)]
    submodule: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "all", require_equals = true)]
    ignore_submodules: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct CombinedArgs {
    /// Dense combined diff (`--cc`), the default for unmerged paths.
    #[arg(long = "cc")]
    cc: bool,
    /// Full combined diff, keeping hunks taken from one parent.
    #[arg(short = 'c', long = "combined")]
    combined: bool,
}

#[derive(Args)]
#[group(skip)]
struct DiffOutput {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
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
    #[arg(long, group = "diff_exclusive")]
    check: bool,
    /// Color moved lines differently (no, default, plain, blocks, zebra, dimmed-zebra).
    #[arg(long, num_args = 0..=1, default_missing_value = "default", require_equals = true, overrides_with = "no_color_moved")]
    color_moved: Option<String>,
    #[arg(long, overrides_with = "color_moved")]
    no_color_moved: bool,
}

#[derive(Args)]
#[group(skip)]
struct DiffContent {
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
}

impl DiffArgs {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
    ) -> Result<u8> {
        let filter = DiffFilter::parse(self.diff_filter.as_deref().unwrap_or_default())?;
        let style = if self.output.quiet || self.output.check {
            HistoryDiff::None
        } else if self.output.stat || self.output.numstat || self.output.shortstat {
            HistoryDiff::Stat
        } else if self.output.name_only || self.output.name_status || self.output.raw {
            HistoryDiff::None
        } else {
            HistoryDiff::Patch
        };
        let whitespace = if self.content.ignore_all_space {
            Whitespace::All
        } else if self.content.ignore_space_change {
            Whitespace::Change
        } else {
            Whitespace::Exact
        };
        let request = DiffRequest {
            combined: if self.merges.combined && !self.merges.cc {
                rgit_core::Combined::Full
            } else {
                rgit_core::Combined::Dense
            },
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
                context: self.content.unified.unwrap_or(3),
                whitespace,
                ignore_blank_lines: self.content.ignore_blank_lines,
                binary: self.content.binary,
                algorithm: if self.content.patience {
                    Some(DiffAlgorithm::Patience)
                } else if self.content.histogram {
                    Some(DiffAlgorithm::Histogram)
                } else if self.content.minimal {
                    Some(DiffAlgorithm::Minimal)
                } else {
                    self.content
                        .diff_algorithm
                        .as_ref()
                        .map(|name| DiffAlgorithm::parse(name.as_bytes()))
                        .transpose()?
                },
                abbreviation: if self.output.full_index || self.content.binary {
                    None
                } else {
                    Some(self.output.abbrev.unwrap_or(7))
                },
            },
            filter: &filter,
            raw: self.output.raw || self.no_index && self.output.name_status,
            check: self.output.check && !self.output.quiet,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: self
                .drivers
                .ignore_submodules
                .as_deref()
                .map(|value| IgnoreSubmodules::parse(value.as_bytes()))
                .transpose()?,
            whitespace: None,
        };
        let repo = if self.no_index {
            crate::external_git::discover(directory)?
        } else {
            Some(Repository::discover_history(directory)?)
        };
        let mut request = request;
        if request.check {
            let settings = crate::external_git::settings(directory, repo.as_ref(), overrides)?;
            request.whitespace =
                crate::external_git::setting(&settings, b"core", None, b"whitespace")
                    .map(|setting| {
                        WhitespaceRules::parse(setting.entry.value.as_deref().unwrap_or_default())
                    })
                    .transpose()?;
        }
        request.submodule = match (&self.drivers.submodule, &repo) {
            (Some(format), _) => SubmoduleFormat::parse(format.as_bytes())?,
            (None, Some(repo)) => repo.diff_submodule_format()?,
            (None, None) => SubmoduleFormat::Short,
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
            if let Some(code) = self.combined_revisions(repo, directory, &request, out)? {
                return Ok(code);
            }
            let source = match (self.cached, self.revisions.as_slice()) {
                (false, []) => DiffSource::IndexToWorktree,
                (true, []) => DiffSource::HeadToIndex,
                (true, [rev]) => DiffSource::TreeToIndex(os_bytes(rev)?),
                (false, [rev]) => DiffSource::TreeToWorktree(os_bytes(rev)?),
                (false, [left, right]) => DiffSource::Trees(os_bytes(left)?, os_bytes(right)?),
                _ => return Err("diff --cached accepts at most one revision".into()),
            };
            let paths = investigation::pathspecs(repo, directory, &self.paths)?;
            (
                repo.diff_report(source, &paths, &request)?,
                repo.object_hash(),
            )
        };
        let moved = match self.color_moved(directory, repo.as_ref(), overrides) {
            Ok(moved) => moved,
            Err(error) => {
                eprintln!("error: {error}");
                return Ok(129);
            }
        };
        for (path, reason) in &report.conversion_warnings {
            crate::line_ending_warning(path, reason);
        }
        if !self.output.quiet {
            let color = !report.diff.patch.is_empty()
                && !self.output.nul
                && self
                    .output
                    .color
                    .mode(b"diff", directory, repo.as_ref(), overrides)?
                    .enabled();
            let moved = if color { moved } else { ColorMoved::No };
            self.print(&report, hash, out, color, moved)?;
        }
        out.flush()?;
        Ok(u8::from(
            (self.output.quiet || self.output.exit_code || self.no_index) && report.different,
        ) | if self.output.check && !report.issues.is_empty() {
            2
        } else {
            0
        })
    }

    /// `diff <merge> <parent>...` and `diff <merge>^!` print a combined diff.
    fn combined_revisions(
        &self,
        repo: &Repository,
        directory: &Path,
        request: &DiffRequest<'_>,
        out: &mut impl Write,
    ) -> Result<Option<u8>> {
        let mut revisions: Vec<Vec<u8>> = self
            .revisions
            .iter()
            .map(|revision| os_bytes(revision).map(|bytes| bytes.to_vec()))
            .collect::<Result<Vec<_>>>()?;
        if let [single] = revisions.as_slice()
            && let Some(merge) = single.strip_suffix(b"^!")
        {
            let parents = repo.commit_parents(BStr::new(merge))?;
            if parents.len() < 2 {
                return Ok(None);
            }
            revisions = std::iter::once(merge.to_vec())
                .chain(parents.iter().map(|id| id.to_string().into_bytes()))
                .collect();
        }
        if revisions.len() < 3 || self.cached {
            return Ok(None);
        }
        if request.style != HistoryDiff::Patch {
            return Err("combined diffs support patch output only".into());
        }
        let paths = investigation::paths(repo, directory, &self.paths)?;
        let parents = revisions[1..]
            .iter()
            .map(|revision| BStr::new(revision.as_slice()))
            .collect::<Vec<_>>();
        let patch = repo.combined_tree_diff(
            BStr::new(revisions[0].as_slice()),
            &parents,
            &paths,
            !self.merges.combined || self.merges.cc,
            &request.content,
        )?;
        out.write_all(&patch)?;
        out.flush()?;
        Ok(Some(u8::from(
            (self.output.quiet || self.output.exit_code) && !patch.is_empty(),
        )))
    }

    fn color_moved(
        &self,
        directory: &Path,
        repo: Option<&Repository>,
        overrides: &[OsString],
    ) -> Result<ColorMoved> {
        if self.output.no_color_moved {
            return Ok(ColorMoved::No);
        }
        if let Some(mode) = &self.output.color_moved {
            return Ok(ColorMoved::parse(mode.as_bytes())?);
        }
        let settings = crate::external_git::settings(directory, repo, overrides)?;
        Ok(
            match crate::external_git::setting(&settings, b"diff", None, b"colormoved") {
                Some(setting) => {
                    ColorMoved::parse(setting.entry.value.as_deref().unwrap_or(b"true"))?
                }
                None => ColorMoved::No,
            },
        )
    }

    fn print(
        &self,
        report: &DiffReport,
        hash: HashKind,
        out: &mut impl Write,
        color: bool,
        moved: ColorMoved,
    ) -> Result<()> {
        if self.output.check {
            return print_issues(out, report);
        }
        if self.output.name_only || self.output.name_status && !self.no_index {
            for entry in &report.entries {
                if self.output.name_status {
                    status(
                        out,
                        entry.code,
                        entry
                            .rename
                            .as_ref()
                            .map(|rename| rename.score)
                            .or(entry.dissimilarity),
                        self.output.nul,
                    )?;
                    if let Some(rename) = &entry.rename {
                        path_field(out, &rename.from, self.output.nul)?;
                    }
                }
                write_entry_path(out, &entry.path, self.output.nul, false)?;
            }
        }
        for row in &report.raw {
            if self.output.raw {
                let endpoint = |pair: Option<rgit_core::diff_plumbing::DiffEndpoint>| {
                    pair.map_or((0, ObjectId::null(hash)), |version| {
                        (version.mode, version.id)
                    })
                };
                let ((old_mode, old), (new_mode, new)) = (endpoint(row.old), endpoint(row.new));
                let (old, new) = (old.to_string(), new.to_string());
                let width = self.output.abbrev.unwrap_or(7).clamp(4, old.len());
                write!(
                    out,
                    ":{old_mode:06o} {new_mode:06o} {} {} ",
                    &old[..width],
                    &new[..width]
                )?;
            }
            if self.output.raw || self.output.name_status && self.no_index {
                status(out, row.status, row.similarity, self.output.nul)?;
                if (!self.no_index || matches!(row.status, b'R' | b'C'))
                    && let Some(from) = &row.from
                {
                    path_field(out, from, self.output.nul)?;
                }
                write_entry_path(out, &row.path, self.output.nul, false)?;
            }
        }
        if self.output.numstat {
            for row in &report.raw {
                self.print_numstat(row, out)?;
            }
        }
        if self.output.stat || (!self.output.shortstat && !self.output.numstat) {
            if color && moved != ColorMoved::No {
                crate::terminal::patch_moved(out, &report.diff.patch, moved)?;
                pretty::diff_colored(
                    out,
                    &rgit_core::log_show::CommitDiff {
                        patch: Vec::new(),
                        stats: report.diff.stats.clone(),
                    },
                    color,
                )?;
            } else {
                pretty::diff_colored(out, &report.diff, color)?;
            }
        }
        if self.output.shortstat {
            pretty::shortstat(out, &report.diff.stats)?;
        }
        Ok(())
    }

    fn print_numstat(&self, row: &RawDiff, out: &mut impl Write) -> Result<()> {
        let Some(stat) = &row.stat else { return Ok(()) };
        pretty::numstat_counts(out, stat)?;
        if self.output.nul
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
            write_entry_path(out, &stat.path, self.output.nul, false)?;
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
            let messages = [
                (WhitespaceError::Trailing, "trailing whitespace"),
                (WhitespaceError::Indent, "space before tab in indent"),
                (WhitespaceError::IndentWithSpaces, "indent with spaces"),
                (WhitespaceError::TabInIndent, "tab in indent"),
            ]
            .into_iter()
            .filter(|(kind, _)| line.errors.contains(kind))
            .map(|(_, message)| message)
            .collect::<Vec<_>>();
            if !messages.is_empty() {
                issue_prefix(out, &issues.path, line.number)?;
                out.write_all(messages.join(", ").as_bytes())?;
                out.write_all(b".\n")?;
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
