//! `rgit blame` arguments, configuration and the human, compatibility,
//! porcelain and incremental presentations.

use std::{
    collections::HashSet,
    ffi::OsString,
    io::{Read, Write},
    ops::RangeInclusive,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use clap::Args;
use rgit_core::{
    Repository,
    blame::{Blame, BlameOptions, Contents, DEFAULT_COPY_SCORE, DEFAULT_MOVE_SCORE, Line, Origin},
    date_format::Date,
    diff_options::DiffAlgorithm,
    log_show::{Commit, Person, trim_line},
    mailmap::Mailmap,
    ref_format::display_width,
    store::config_stack::{self, Setting},
};

use crate::{Result, investigation::paths, native_path, os_bytes, write_entry_path};

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
pub struct BlameArgs {
    #[command(flatten)]
    traversal: BlameTraversal,
    #[command(flatten)]
    format: BlameFormat,
    #[command(flatten)]
    display: BlameDisplay,
    #[command(flatten)]
    targets: BlameTargets,
}

struct IgnoreFiles(Vec<OsString>);

impl clap::Args for IgnoreFiles {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg(
            clap::Arg::new("ignore-revs-file")
                .long("ignore-revs-file")
                .value_name("FILE")
                .value_parser(clap::value_parser!(OsString))
                .action(clap::ArgAction::Append),
        )
        .arg(
            clap::Arg::new("no-ignore-revs-file")
                .long("no-ignore-revs-file")
                .action(clap::ArgAction::SetTrue)
                .overrides_with("no-ignore-revs-file"),
        )
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

impl clap::FromArgMatches for IgnoreFiles {
    fn from_arg_matches(args: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        // A negation clears earlier files, including defaults, but files
        // named after the last negation still apply.
        let mut files = Vec::new();
        let reset = if args.get_flag("no-ignore-revs-file") {
            files.push(OsString::new());
            args.index_of("no-ignore-revs-file").unwrap_or_default()
        } else {
            0
        };
        if let (Some(indices), Some(values)) = (
            args.indices_of("ignore-revs-file"),
            args.get_raw("ignore-revs-file"),
        ) {
            files.extend(
                indices
                    .zip(values)
                    .filter(|(i, _)| *i > reset)
                    .map(|(_, v)| v.to_owned()),
            );
        }
        Ok(Self(files))
    }

    fn update_from_arg_matches(
        &mut self,
        args: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(args)?;
        Ok(())
    }
}

#[derive(Args)]
#[group(skip)]
struct BlameTraversal {
    #[arg(long, conflicts_with = "contents")]
    reverse: bool,
    #[arg(long)]
    first_parent: bool,
    #[arg(short = 'L', value_parser = line_range)]
    range: Option<RangeInclusive<usize>>,
    #[arg(long = "ignore-rev", value_name = "REV")]
    ignore_revs: Vec<OsString>,
    #[command(flatten)]
    ignore_files: IgnoreFiles,
    #[arg(short = 'w')]
    ignore_whitespace: bool,
    /// `-M[<num>]`, rewritten by argument normalization.
    #[arg(long, hide = true, num_args = 0..=1, require_equals = true, default_missing_value = "")]
    moves: Option<String>,
    /// `-C[<num>]`, rewritten by argument normalization; may repeat.
    #[arg(long, hide = true, num_args = 0..=1, require_equals = true, default_missing_value = "")]
    copies: Vec<String>,
}

#[derive(Args)]
#[group(skip)]
struct BlameFormat {
    #[arg(short = 'p', long, conflicts_with_all = ["line_porcelain", "incremental"])]
    porcelain: bool,
    #[arg(long, conflicts_with = "incremental")]
    line_porcelain: bool,
    #[arg(long)]
    incremental: bool,
    #[arg(short = 's')]
    suppress_author: bool,
    #[arg(long, overrides_with = "no_mailmap")]
    mailmap: bool,
    #[arg(long, overrides_with = "mailmap")]
    no_mailmap: bool,
    #[arg(long, value_name = "FILE")]
    contents: Option<OsString>,
    #[arg(short = 'b')]
    blank_boundary: bool,
}

#[derive(Args)]
#[group(skip)]
struct BlameDisplay {
    #[arg(long, overrides_with = "no_root")]
    root: bool,
    #[arg(long, overrides_with = "root")]
    no_root: bool,
    #[arg(short = 'e', long = "show-email", overrides_with = "no_show_email")]
    show_email: bool,
    #[arg(long, overrides_with = "show_email")]
    no_show_email: bool,
    #[arg(short = 'f', long = "show-name")]
    show_name: bool,
    #[arg(short = 'n', long = "show-number")]
    show_number: bool,
    #[arg(short = 'l')]
    long_rev: bool,
    #[arg(short = 't')]
    raw_time: bool,
}

#[derive(Args)]
#[group(skip)]
struct BlameTargets {
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "", overrides_with = "no_abbrev")]
    abbrev: Option<String>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long)]
    date: Option<String>,
    #[arg(short = 'c')]
    compat: bool,
    #[arg(long, value_name = "ALGORITHM")]
    diff_algorithm: Option<OsString>,
    #[arg(long)]
    minimal: bool,
    #[arg(long)]
    no_textconv: bool,
    #[arg(num_args = 0..=2)]
    operands: Vec<OsString>,
    #[arg(last = true)]
    path: Option<OsString>,
}

/// `first,last` in either order, `first,+count` or `first,-count`. An
/// omitted end is open.
fn line_range(spec: &str) -> std::result::Result<RangeInclusive<usize>, &'static str> {
    let (first, last) = spec.split_once(',').unwrap_or((spec, ""));
    let start: usize = match first {
        "" => 1,
        first => first.parse().map_err(|_| "invalid start line")?,
    };
    let (first, last) = match last.as_bytes().first() {
        None if spec.is_empty() => return Err("use a numeric start,end range"),
        None => (start, usize::MAX),
        Some(b'+' | b'-') if first.is_empty() => return Err("invalid start line"),
        Some(sign @ (b'+' | b'-')) => {
            let distance = last[1..]
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or("invalid line count")?;
            if *sign == b'+' {
                (start, start.saturating_add(distance))
            } else {
                (start.saturating_sub(distance).max(1), start)
            }
        }
        Some(_) => {
            let last: usize = last.parse().map_err(|_| "invalid end line")?;
            (start.min(last), start.max(last))
        }
    };
    if first == 0 {
        return Err("line ranges start at 1");
    }
    Ok(first..=last)
}

/// The first line of a message that is not blank, as written, or the commit
/// ID when there is none.
fn summary(message: &[u8], id: rgit_core::ObjectId) -> std::borrow::Cow<'_, [u8]> {
    message
        .split(|&byte| byte == b'\n')
        .find(|line| !trim_line(line).is_empty())
        .map_or_else(|| format!("({id})").into_bytes().into(), Into::into)
}

fn score(value: &str, default: usize) -> Result<usize> {
    if value.is_empty() {
        Ok(default)
    } else {
        Ok(value.parse().map_err(|_| "invalid blame score")?)
    }
}

/// Last value of a single-valued key in Git's configuration order.
fn setting<'a>(settings: &'a [Setting], key: &str) -> Option<&'a Setting> {
    settings
        .iter()
        .rev()
        .find(|setting| config_stack::matches_key(&setting.entry, key.as_bytes()).unwrap_or(false))
}

fn flag(settings: &[Setting], key: &str) -> Result<bool> {
    Ok(match setting(settings, key) {
        Some(setting) => setting.entry.boolean()?,
        None => false,
    })
}

struct Display<'a> {
    show_root: bool,
    blank_boundary: bool,
    show_email: bool,
    mark_ignored: bool,
    mark_unblamable: bool,
    date: Date<'a>,
    raw_time: bool,
}

pub fn blame(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &BlameArgs,
) -> Result<u8> {
    blame_inner(directory, overrides, out, args, args.targets.compat)
}

pub fn annotate(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &BlameArgs,
) -> Result<u8> {
    blame_inner(directory, overrides, out, args, true)
}

fn blame_inner(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &BlameArgs,
    compat: bool,
) -> Result<u8> {
    let (revision, path) = match (&args.targets.operands[..], &args.targets.path) {
        ([], Some(path)) | ([path], None) => (None, path),
        ([revision], Some(path)) | ([revision, path], None) => (Some(os_bytes(revision)?), path),
        _ => return Err("blame requires a path and at most one revision".into()),
    };
    let repo = Repository::discover_history(directory)?;
    let normalized = paths(&repo, directory, std::slice::from_ref(path))?;
    let settings = repo.config_stack(directory, None, true, overrides)?;

    // `--diff-algorithm`, then `--minimal`, then `diff.algorithm`.
    let diff_algorithm = match (&args.targets.diff_algorithm, args.targets.minimal) {
        (Some(name), _) => DiffAlgorithm::parse(os_bytes(name)?)?,
        (None, true) => DiffAlgorithm::Minimal,
        (None, false) => match setting(&settings, "diff.algorithm") {
            Some(setting) => {
                DiffAlgorithm::parse(setting.entry.value.as_deref().unwrap_or_default())?
            }
            None => DiffAlgorithm::Myers,
        },
    };
    let mut options = BlameOptions {
        range: args.traversal.range.clone(),
        reverse: args.traversal.reverse,
        first_parent: args.traversal.first_parent,
        ignore_whitespace: args.traversal.ignore_whitespace,
        diff_algorithm,
        no_textconv: args.targets.no_textconv,
        ..BlameOptions::default()
    };
    // Configured lists come first, followed by command-line files. An empty
    // name or `--no-ignore-revs-file` forgets every file named before it.
    // Match Git 2.56: never load `.git-blame-ignore-revs` unless configured
    // via `blame.ignoreRevsFile` or passed via `--ignore-revs-file`.
    let top = repo.work_dir().unwrap_or(directory).to_path_buf();
    let mut files = Vec::new();
    for setting in settings.iter().filter(|setting| {
        config_stack::matches_key(&setting.entry, b"blame.ignorerevsfile").unwrap_or(false)
    }) {
        match setting.entry.value.as_deref() {
            None | Some(b"") => files.clear(),
            Some(name) => files.push(top.join(native_path(name)?)),
        }
    }
    for name in &args.traversal.ignore_files.0 {
        if name.is_empty() {
            files.clear();
        } else {
            files.push(directory.join(name));
        }
    }
    for file in files {
        let data = std::fs::read(&file).map_err(|error| {
            format!(
                "could not open object name list: {}: {error}",
                file.display()
            )
        })?;
        options
            .ignore_revs
            .extend(repo.blame_ignore_revs_file(&data)?);
    }
    for revision in &args.traversal.ignore_revs {
        options
            .ignore_revs
            .insert(repo.blame_ignore_rev(os_bytes(revision)?)?);
    }
    if let Some(moves) = &args.traversal.moves {
        options.moves = Some(score(moves, DEFAULT_MOVE_SCORE)?);
    }
    if !args.traversal.copies.is_empty() {
        let level = args.traversal.copies.len().min(3) as u8;
        let value = args
            .traversal
            .copies
            .iter()
            .rev()
            .find(|value| !value.is_empty())
            .map_or(Ok(DEFAULT_COPY_SCORE), |value| {
                score(value, DEFAULT_COPY_SCORE)
            })?;
        options.copies = Some((level, value));
    }
    if let Some(source) = &args.format.contents {
        let data = if source == "-" {
            let mut data = Vec::new();
            crate::runner::stdin().read_to_end(&mut data)?;
            data
        } else {
            std::fs::read(directory.join(source))?
        };
        let label = if source == "-" {
            b"standard input".to_vec()
        } else {
            os_bytes(source)?.to_vec()
        };
        options.contents = Some(Contents { data, label });
    }

    let blame = repo.blame_with_options(revision, &normalized[0], &options)?;
    let mailmap = Mailmap::from_config(
        &repo,
        directory,
        overrides,
        Some(!args.format.no_mailmap),
        None,
    )?;
    crate::metadata_cli::report_mailmap_link(&mailmap);
    let date_name = match &args.targets.date {
        Some(date) => Some(date.clone()),
        None => setting(&settings, "blame.date")
            .and_then(|setting| setting.entry.value.as_deref())
            .map(|value| String::from_utf8_lossy(value).into_owned()),
    };
    let display = Display {
        show_root: if args.display.root || args.display.no_root {
            args.display.root
        } else {
            flag(&settings, "blame.showroot")?
        },
        blank_boundary: args.format.blank_boundary || flag(&settings, "blame.blankboundary")?,
        show_email: if args.display.show_email || args.display.no_show_email {
            args.display.show_email
        } else {
            flag(&settings, "blame.showemail")?
        },
        mark_ignored: flag(&settings, "blame.markignoredlines")?,
        mark_unblamable: flag(&settings, "blame.markunblamablelines")?,
        date: Date::parse(Some(date_name.as_deref().unwrap_or("iso")))?,
        raw_time: args.display.raw_time,
    };
    let mut output = Vec::new();
    if args.format.incremental {
        porcelain(&mut output, &blame, &mailmap, &display, Layout::Incremental)?;
    } else if args.format.porcelain || args.format.line_porcelain {
        let layout = if args.format.line_porcelain {
            Layout::Lines
        } else {
            Layout::Groups
        };
        porcelain(&mut output, &blame, &mailmap, &display, layout)?;
    } else {
        let abbrev = match (
            &args.targets.abbrev,
            args.display.long_rev,
            args.targets.no_abbrev.no_abbrev,
        ) {
            (_, true, _) | (_, false, true) => Some(Some(usize::MAX)),
            (Some(value), false, false) if !value.is_empty() => {
                let digits = value.parse::<usize>().map_err(|_| "invalid --abbrev")?;
                // --abbrev=0 selects the same full-width column as -l.
                Some(Some(if digits == 0 { usize::MAX } else { digits }))
            }
            _ => {
                // The repository's default abbreviation does not include
                // command-line or global overrides. Use the same stack as
                // the other display settings, before adding marker columns.
                let configured = setting(&settings, "core.abbrev")
                    .and_then(|setting| setting.entry.value.as_deref());
                match configured {
                    None => Some(None),
                    Some(raw) if raw.eq_ignore_ascii_case(b"auto") => Some(None),
                    // With "no", a boundary marker precedes the full ID.
                    // With -l, it replaces the first digit instead.
                    Some(raw)
                        if [b"no".as_slice(), b"off", b"false"]
                            .iter()
                            .any(|v| raw.eq_ignore_ascii_case(v)) =>
                    {
                        None
                    }
                    Some(raw) => {
                        let n =
                            usize::try_from(rgit_core::store::config_query::parse_integer(raw)?)?;
                        if !(4..=repo.object_hash().byte_len() * 2).contains(&n) {
                            return Err("core.abbrev length out of range".into());
                        }
                        Some(Some(n))
                    }
                }
            }
        };
        let path = &normalized[0];
        human(
            &mut output,
            &repo,
            &blame,
            &mailmap,
            &display,
            args,
            (path, abbrev, compat),
        )?;
    }
    out.write_all(&output)?;
    Ok(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Groups,
    Lines,
    Incremental,
}

fn boundary(origin: &Origin, display: &Display<'_>) -> bool {
    origin.range_boundary || (origin.boundary && !display.show_root)
}

/// The synthetic identity of uncommitted lines.
fn uncommitted(origin: &Origin) -> (&'static [u8], &'static [u8]) {
    if origin.contents.is_some() {
        (b"External file (--contents)", b"external.file")
    } else {
        (b"Not Committed Yet", b"not.committed.yet")
    }
}

fn now() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

fn porcelain(
    out: &mut Vec<u8>,
    blame: &Blame,
    mailmap: &Mailmap,
    display: &Display<'_>,
    layout: Layout,
) -> Result<()> {
    let mut seen = HashSet::new();
    // A commit that supplied lines from several files names one on each group.
    let mut first_path = std::collections::HashMap::new();
    let mut several = HashSet::new();
    for origin in &blame.origins {
        if *first_path.entry(origin.id).or_insert(&origin.path) != &origin.path {
            several.insert(origin.id);
        }
    }
    // Line porcelain repeats the same metadata for each origin. Refer
    // back to the first rendered bytes, including its exact path identity.
    let mut metadata: Vec<Option<std::ops::Range<usize>>> = if layout == Layout::Lines {
        vec![None; blame.origins.len()]
    } else {
        Vec::new()
    };
    let mut group_end = 0;
    let now = now()?;
    for (i, line) in blame.lines.iter().enumerate() {
        let origin = &blame.origins[line.origin];
        let starts = i == group_end;
        if layout == Layout::Incremental && !starts {
            continue;
        }
        write!(out, "{} {} {}", origin.id, line.original, line.final_number)?;
        if starts {
            group_end = i + 1;
            while let Some(next) = blame.lines.get(group_end) {
                if next.origin != line.origin
                    || next.original != line.original + group_end - i
                    || (next.ignored, next.unblamable) != (line.ignored, line.unblamable)
                {
                    break;
                }
                group_end += 1;
            }
            write!(out, " {}", group_end - i)?;
        }
        writeln!(out)?;
        if let Some(Some(range)) = metadata.get(line.origin) {
            out.extend_from_within(range.clone());
        } else {
            let start = out.len();
            let first = layout == Layout::Lines || seen.insert(origin.id);
            let ambiguous = starts && several.contains(&origin.id);
            if first {
                if let Some(data) = &origin.commit {
                    let commit = Commit::parse(data, origin.id.kind())?;
                    person(out, "author", &mailmap.map_person(&commit.author))?;
                    person(out, "committer", &mailmap.map_person(&commit.committer))?;
                    out.write_all(b"summary ")?;
                    out.write_all(&summary(commit.message, origin.id))?;
                    out.write_all(b"\n")?;
                } else {
                    let (name, email) = uncommitted(origin);
                    for label in ["author", "committer"] {
                        write!(out, "{label} ")?;
                        out.write_all(name)?;
                        write!(out, "\n{label}-mail <")?;
                        out.write_all(email)?;
                        write!(out, ">\n{label}-time {now}\n{label}-tz +0000\n")?;
                    }
                    out.write_all(b"summary Version of ")?;
                    out.write_all(&origin.path)?;
                    out.write_all(b" from ")?;
                    out.write_all(origin.contents.as_deref().unwrap_or(&origin.path))?;
                    out.write_all(b"\n")?;
                }
                if boundary(origin, display) {
                    out.write_all(b"boundary\n")?;
                }
            }
            if layout == Layout::Incremental || first || ambiguous {
                if let Some((parent, path)) = &origin.previous {
                    write!(out, "previous {parent} ")?;
                    write_entry_path(out, path, false, false)?;
                }
                out.write_all(b"filename ")?;
                write_entry_path(out, &origin.path, false, false)?;
            }
            if let Some(slot) = metadata.get_mut(line.origin) {
                *slot = Some(start..out.len());
            }
        }
        if layout == Layout::Incremental {
            continue;
        }
        if display.mark_ignored && line.ignored {
            out.write_all(b"ignored\n")?;
        }
        if display.mark_unblamable && line.unblamable {
            out.write_all(b"unblamable\n")?;
        }
        out.write_all(b"\t")?;
        out.write_all(&line.text)?;
        if !line.text.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn person(out: &mut impl Write, label: &str, person: &Person<'_>) -> Result<()> {
    write!(out, "{label} ")?;
    out.write_all(person.name)?;
    write!(out, "\n{label}-mail <")?;
    out.write_all(person.email)?;
    write!(
        out,
        ">\n{label}-time {}\n{label}-tz {}\n",
        person.seconds, person.zone
    )?;
    Ok(())
}

fn markers(origin: &Origin, line: &Line, display: &Display<'_>, compat: bool) -> String {
    let mut prefix = String::new();
    if !compat && boundary(origin, display) {
        prefix.push('^');
    }
    if display.mark_ignored && line.ignored {
        prefix.push('?');
    }
    if display.mark_unblamable && line.unblamable {
        prefix.push('*');
    }
    prefix
}

/// Author column text and the formatted date of one origin.
fn identity(origin: &Origin, mailmap: &Mailmap, display: &Display<'_>) -> Result<(String, String)> {
    let render = |person: &Person<'_>| {
        if display.raw_time {
            Date::Raw.render(person)
        } else {
            display.date.render(person)
        }
    };
    let name = |person: &Person<'_>| {
        if display.show_email {
            format!("<{}>", String::from_utf8_lossy(person.email))
        } else {
            String::from_utf8_lossy(person.name).into_owned()
        }
    };
    let Some(data) = &origin.commit else {
        let (author, email) = uncommitted(origin);
        let person = Person {
            raw: b"",
            name: author,
            email,
            seconds: now()?,
            zone: "+0000",
        };
        return Ok((name(&person), render(&person)));
    };
    let commit = Commit::parse(data, origin.id.kind())?;
    let author = mailmap.map_person(&commit.author);
    Ok((name(&author), render(&author)))
}

/// Pad a date like Git's blame columns: fixed widths per style, with custom
/// formats right-aligned in ten columns.
fn date_column(date: &str, display: &Display<'_>) -> String {
    let width = if display.raw_time {
        0
    } else {
        match display.date {
            Date::Iso | Date::Strict => 25,
            Date::Default => 30,
            Date::Rfc => 31,
            Date::Relative => 22,
            Date::Short | Date::Unix => 10,
            Date::Raw => 0,
            Date::Custom(_) => return format!("{date:>10}"),
        }
    };
    format!("{date:<width$}")
}

fn digits(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

fn human(
    out: &mut impl Write,
    repo: &Repository,
    blame: &Blame,
    mailmap: &Mailmap,
    display: &Display<'_>,
    args: &BlameArgs,
    (path, abbrev, compat): (&[u8], Option<Option<usize>>, bool),
) -> Result<()> {
    let used: Vec<bool> = {
        let mut used = vec![false; blame.origins.len()];
        for line in &blame.lines {
            used[line.origin] = true;
        }
        used
    };
    let hex_len = repo.object_hash().byte_len() * 2;
    // Git 2.56 reserves a marker column only for visible markers. In
    // particular a root outside the selected -L range does not widen it.
    let width = match abbrev {
        None => None,
        Some(requested) => {
            let requested = requested.map(|n| n.clamp(4, hex_len));
            let mut width = requested.unwrap_or(0);
            let mut abbreviations = None;
            for (origin, _) in blame.origins.iter().zip(&used).filter(|(_, used)| **used) {
                if !origin.id.is_null() {
                    let view = match &mut abbreviations {
                        Some(view) => view,
                        None => abbreviations.insert(repo.abbreviations(requested)?),
                    };
                    width = width.max(view.abbreviate(origin.id)?.len());
                }
            }
            if width == 0 {
                width = 7;
            }
            let any = |test: &dyn Fn(&Line) -> bool| blame.lines.iter().any(test);
            if !compat
                && !display.blank_boundary
                && any(&|line| boundary(&blame.origins[line.origin], display))
            {
                width += 1;
            }
            // One column serves both markers; a line never carries both.
            if any(&|line| {
                display.mark_ignored && line.ignored || display.mark_unblamable && line.unblamable
            }) {
                width += 1;
            }
            Some(width.min(hex_len))
        }
    };
    let identities: Vec<_> = blame
        .origins
        .iter()
        .map(|origin| identity(origin, mailmap, display))
        .collect::<Result<_>>()?;
    let lines = &blame.lines;
    let author_widths: Vec<usize> = identities
        .iter()
        .map(|(author, _)| display_width(author.as_bytes()))
        .collect();
    let author_width = lines
        .iter()
        .map(|line| author_widths[line.origin])
        .max()
        .unwrap_or(0);
    let final_width = lines
        .iter()
        .map(|line| line.final_number)
        .max()
        .map_or(1, digits);
    let original_width = lines
        .iter()
        .map(|line| line.original)
        .max()
        .map_or(1, digits);
    let path_width = lines
        .iter()
        .map(|line| blame.origins[line.origin].path.len())
        .max()
        .unwrap_or(0);
    // As in Git, a line that came from another path shows every name.
    let show_path = args.display.show_name
        || lines
            .iter()
            .any(|line| blame.origins[line.origin].path != path);
    let hexes: Vec<String> = blame
        .origins
        .iter()
        .map(|origin| origin.id.to_string())
        .collect();
    let origin_columns: Vec<String> = blame
        .origins
        .iter()
        .enumerate()
        .map(|(idx, _)| {
            let (author, date) = &identities[idx];
            if compat {
                format!("\t({author:>10}\t{date}\t")
            } else if !args.format.suppress_author {
                let pad = author_width.saturating_sub(author_widths[idx]);
                format!("({author}{:pad$} {} ", "", date_column(date, display))
            } else {
                String::new()
            }
        })
        .collect();
    for line in lines {
        let origin = &blame.origins[line.origin];
        let hex = &hexes[line.origin];
        if (display.blank_boundary && boundary(origin, display)) && origin.commit.is_some() {
            let blank = width.unwrap_or(hex_len);
            write!(out, "{:blank$}", "")?;
        } else {
            let prefix = markers(origin, line, display, compat);
            let digits = match width {
                Some(width) => width.saturating_sub(prefix.len()).min(hex_len),
                // Even with core.abbrev=no, Git caps the marked
                // column at the maximum supported hex ID length.
                None => hex_len.min(64 - prefix.len()),
            };
            write!(out, "{prefix}{}", &hex[..digits])?;
        }
        if compat {
            out.write_all(origin_columns[line.origin].as_bytes())?;
            write!(out, "{})", line.final_number)?;
        } else {
            out.write_all(b" ")?;
            if show_path {
                out.write_all(&origin.path)?;
                write!(out, "{:pad$} ", "", pad = path_width - origin.path.len())?;
            }
            if args.display.show_number {
                write!(out, "{:>original_width$} ", line.original)?;
            }
            if !args.format.suppress_author {
                out.write_all(origin_columns[line.origin].as_bytes())?;
            }
            write!(out, "{:>final_width$}) ", line.final_number)?;
        }
        out.write_all(&line.text)?;
        if !line.text.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use clap::Parser;
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};

    use super::*;

    fn git(root: &Path, args: &[&str], ts: usize) -> Result<Vec<u8>> {
        let stamp = format!("{ts} +0000");
        let mut cmd = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(name);
            }
        }
        let out = cmd
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
            .env("GIT_AUTHOR_NAME", "Perf Oracle")
            .env("GIT_AUTHOR_EMAIL", "oracle@example.invalid")
            .env("GIT_COMMITTER_NAME", "Perf Oracle")
            .env("GIT_COMMITTER_EMAIL", "oracle@example.invalid")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .args(["-c", "gc.auto=0"])
            .args(args)
            .output()?;
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    #[test]
    fn blame_human_over_105_origins_reuses_abbreviations_and_matches_c_git() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"], 1_700_000_000)?;
        let mut content = String::new();
        for i in 0..105usize {
            content.push_str(&format!("line {i:03} content\n"));
            fs::write(root.join("file.txt"), &content)?;
            git(root, &["add", "file.txt"], 1_700_000_000 + i * 60)?;
            git(
                root,
                &["commit", "-qm", &format!("c{i:03}")],
                1_700_000_000 + i * 60,
            )?;
        }
        git(root, &["repack", "-adq"], 1_700_100_000)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
            1_700_100_000,
        )?;
        let expected = git(root, &["blame", "file.txt"], 1_700_100_000)?;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            blame: BlameArgs,
        }
        let parsed = Wrap::try_parse_from(["blame", "file.txt"])?;
        let canonical = dunce::canonicalize(root)?;
        let mut actual = Vec::new();
        reset_hotpath_counters();
        blame(&canonical, &[], &mut actual, &parsed.blame)?;
        let c = hotpath_counters();
        assert_eq!(
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected)
        );
        assert!(
            c.pack_catalog_opens <= 3,
            "expected O(1) pack catalog opens across 105 blame origins in CLI, got {c:?}"
        );
        Ok(())
    }
}
