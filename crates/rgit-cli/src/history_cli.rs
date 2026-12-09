//! Shared history options and the patch-equivalence commands.

use std::{
    ffi::OsString,
    io::{self, Write},
    ops::Deref,
    path::Path,
};

use clap::{ArgMatches, Args, Subcommand};
use rgit_core::{
    Error, GraphLimits, Repository,
    history_filter::FilterOptions,
    patch_id::{self, Mode},
    rev_list::{RevListOptions, Side},
    store::{self, HashKind},
};

use crate::{Command, Result, os_bytes, parse_date, query_cli};

#[derive(Subcommand)]
pub enum HistoryCommand {
    /// Walk commit history.
    Log(Box<crate::daily::Log>),
    /// Compute identifiers for patches read from stdin.
    PatchId(Box<PatchIdArgs>),
    /// Identify commits with an equivalent change upstream.
    Cherry(Box<CherryArgs>),
}

#[derive(Args)]
pub struct FilterArgs {
    #[arg(long, value_name = "PATTERN")]
    author: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    committer: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    grep: Vec<OsString>,
    #[arg(short = 'i', long = "regexp-ignore-case")]
    ignore_case: bool,
    #[arg(short = 'F', long)]
    fixed_strings: bool,
    #[arg(long)]
    invert_grep: bool,
    #[arg(long)]
    all_match: bool,
    #[arg(long, visible_alias = "after", value_name = "DATE")]
    since: Option<String>,
    #[arg(long, visible_alias = "before", value_name = "DATE")]
    until: Option<String>,
}

impl FilterArgs {
    pub fn options(&self) -> Result<FilterOptions> {
        let patterns = |values: &[OsString]| -> Result<Vec<Vec<u8>>> {
            values
                .iter()
                .map(|arg| Ok(os_bytes(arg)?.to_vec()))
                .collect()
        };
        Ok(FilterOptions {
            author: patterns(&self.author)?,
            committer: patterns(&self.committer)?,
            grep: patterns(&self.grep)?,
            fixed: self.fixed_strings,
            ignore_case: self.ignore_case,
            invert_grep: self.invert_grep,
            all_match: self.all_match,
            since: self.since.as_deref().map(history_date).transpose()?,
            until: self.until.as_deref().map(history_date).transpose()?,
        })
    }

    fn active(&self) -> bool {
        !(self.author.is_empty()
            && self.committer.is_empty()
            && self.grep.is_empty()
            && self.since.is_none()
            && self.until.is_none())
    }
}

pub(crate) fn history_date(value: &str) -> Result<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.strip_prefix('@').unwrap_or(value).parse() {
        return Ok(seconds);
    }
    iso_seconds(value).ok_or_else(|| format!("invalid history date '{value}'").into())
}

fn iso_seconds(value: &str) -> Option<i64> {
    if value
        .as_bytes()
        .get(0..10)
        .is_some_and(|part| part[4] == b'-' && part[7] == b'-')
    {
        let (year, month, day) = (
            value.get(..4)?.parse::<u32>().ok()?,
            value.get(5..7)?.parse::<usize>().ok()?,
            value.get(8..10)?.parse::<u32>().ok()?,
        );
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = [
            31,
            28 + u32::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if day == 0 || day > *days.get(month.checked_sub(1)?)? {
            return None;
        }
        if value.len() == 10 {
            return parse_date(&format!("{value}T00:00:00Z")).map(|(seconds, _)| seconds);
        }
        let (clock, mut zone) = if value.as_bytes().get(16) == Some(&b':') {
            (value.get(..19)?, value.get(19..)?)
        } else {
            (value.get(..16)?, value.get(16..)?)
        };
        if let Some(fraction) = zone.strip_prefix('.') {
            let end = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if end == 0 {
                return None;
            }
            zone = &fraction[end..];
        }
        let zone = if zone.is_empty() { "Z" } else { zone };
        let suffix = if clock.len() == 16 { ":00" } else { "" };
        parse_date(&format!("{clock}{suffix}{zone}")).map(|(seconds, _)| seconds)
    } else if value.starts_with('@') {
        parse_date(value).map(|(seconds, _)| seconds)
    } else {
        None
    }
}

#[derive(Args)]
pub struct WalkArgs {
    #[arg(long)]
    all: bool,
    #[arg(long)]
    branches: bool,
    #[arg(long)]
    tags: bool,
    #[arg(long)]
    remotes: bool,
    #[arg(long)]
    first_parent: bool,
    #[arg(long)]
    merges: bool,
    #[arg(long)]
    no_merges: bool,
    #[arg(short = 'n', long)]
    max_count: Option<usize>,
    #[arg(long, default_value_t = 0)]
    skip: usize,
    #[arg(long)]
    reverse: bool,
}

impl WalkArgs {
    pub fn options(&self) -> RevListOptions {
        RevListOptions {
            all: self.all,
            branches: self.branches,
            tags: self.tags,
            remotes: self.remotes,
            first_parent: self.first_parent,
            merges: self.merges,
            no_merges: self.no_merges,
            max_count: self.max_count,
            skip: self.skip,
            reverse: self.reverse,
            objects: false,
        }
    }
}

#[derive(Args)]
#[group(skip)]
pub struct RevList {
    #[command(flatten)]
    existing: query_cli::RevList,
    #[command(flatten)]
    filters: FilterArgs,
}

impl Deref for RevList {
    type Target = query_cli::RevList;

    fn deref(&self) -> &Self::Target {
        &self.existing
    }
}

#[derive(Args)]
pub struct PatchIdArgs {
    #[arg(long, conflicts_with_all = ["unstable", "verbatim"])]
    stable: bool,
    #[arg(long, conflicts_with = "verbatim")]
    unstable: bool,
    #[arg(long)]
    verbatim: bool,
}

#[derive(Args)]
pub struct CherryArgs {
    #[arg(short = 'v')]
    verbose: bool,
    upstream: Option<OsString>,
    head: Option<OsString>,
    limit: Option<OsString>,
}

pub fn run(
    command: &Command,
    rev_list: Option<&ArgMatches>,
    directory: &Path,
    out: &mut impl Write,
) -> Result<Option<u8>> {
    match command {
        Command::RevList(args) if args.filters.active() => {
            filtered_rev_list(
                rev_list.ok_or("missing rev-list arguments")?,
                &args.filters,
                directory,
                out,
            )?;
        }
        Command::History(HistoryCommand::PatchId(args)) => {
            let (hash, configured) = match Repository::discover_history(directory) {
                Ok(repo) => {
                    let enabled = |key| {
                        repo.config_bytes(key).is_some_and(|b| {
                            [b"true".as_slice(), b"yes", b"on", b"1"]
                                .iter()
                                .any(|value| b.eq_ignore_ascii_case(value))
                        })
                    };
                    let mode = if enabled("patchid.verbatim") {
                        Mode::Verbatim
                    } else if enabled("patchid.stable") {
                        Mode::Stable
                    } else {
                        Mode::Unstable
                    };
                    (repo.object_hash(), mode)
                }
                Err(Error::Store(error)) if matches!(*error, store::Error::NotRepository(_)) => {
                    (HashKind::Sha1, Mode::Unstable)
                }
                Err(error) => return Err(error.into()),
            };
            let mode = if args.verbatim {
                Mode::Verbatim
            } else if args.stable {
                Mode::Stable
            } else if args.unstable {
                Mode::Unstable
            } else {
                configured
            };
            patch_id::read(io::stdin().lock(), hash, mode, |entry| {
                writeln!(out, "{} {}", entry.patch, entry.commit)
            })
            .map_err(|err| match err {
                Error::Io(io) => io.into(),
                other => Box::new(other) as Box<dyn std::error::Error>,
            })?;
        }
        Command::History(HistoryCommand::Cherry(args)) => {
            let repo = Repository::discover_history(directory)?;
            let rows = repo.cherry(
                args.upstream.as_deref().map(os_bytes).transpose()?,
                args.head.as_deref().map(os_bytes).transpose()?,
                args.limit.as_deref().map(os_bytes).transpose()?,
                args.verbose,
            )?;
            for row in rows {
                let sign = if row.equivalent { '-' } else { '+' };
                if args.verbose {
                    write!(out, "{sign} {} ", row.id)?;
                    out.write_all(&row.subject)?;
                    writeln!(out)?;
                } else {
                    writeln!(out, "{sign} {}", row.id)?;
                }
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn filtered_rev_list(
    matches: &ArgMatches,
    filters: &FilterArgs,
    directory: &Path,
    out: &mut impl Write,
) -> Result<()> {
    let flag = |id| matches.get_flag(id);
    let options = RevListOptions {
        all: flag("all"),
        branches: flag("branches"),
        tags: flag("tags"),
        remotes: flag("remotes"),
        first_parent: flag("first_parent"),
        merges: flag("merges"),
        no_merges: flag("no_merges"),
        max_count: matches.get_one::<usize>("max_count").copied(),
        skip: matches
            .get_one::<usize>("skip")
            .copied()
            .unwrap_or_default(),
        reverse: flag("reverse"),
        objects: flag("objects"),
    };
    let revisions = matches
        .get_many::<OsString>("revisions")
        .into_iter()
        .flatten()
        .map(|arg| os_bytes(arg))
        .collect::<Result<Vec<_>>>()?;
    if revisions.is_empty() && !options.has_ref_selectors() {
        return Err("rev-list needs at least one revision or ref selector".into());
    }
    let (count, marks) = (flag("count"), flag("left_right"));
    if count && marks && options.objects {
        return Err("marked counting and --objects cannot be used together".into());
    }
    let repo = Repository::discover_queries(directory)?;
    let result = repo.rev_list_filtered(
        &revisions,
        &options,
        GraphLimits::default(),
        &filters.options()?,
    )?;
    if count {
        let total = result.commits.len() + result.objects.len();
        if marks {
            let left = result
                .commits
                .iter()
                .filter(|row| row.side == Side::Left)
                .count();
            writeln!(out, "{left}\t{}", total - left)?;
        } else {
            writeln!(out, "{total}")?;
        }
        return Ok(());
    }
    for row in result.commits {
        if marks {
            out.write_all(if row.side == Side::Left { b"<" } else { b">" })?;
        }
        writeln!(out, "{}", row.id)?;
    }
    for row in result.objects {
        write!(out, "{} ", row.id)?;
        out.write_all(row.name.split(|&b| b == b'\n').next().unwrap_or_default())?;
        writeln!(out)?;
    }
    Ok(())
}
