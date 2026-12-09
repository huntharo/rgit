use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    io::Write,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{Args, Subcommand, ValueEnum};
use rgit_core::{
    BStr, Repository,
    archive::ArchiveFormat,
    blame::{Blame, Origin},
    bundle::BundleHeader,
    log_show::{Commit, Person},
    write::{BisectAction, BisectMark, BisectOutcome, publish_interchange_file},
};

use crate::{
    Command, Result, os_bytes, pretty::subject, repo_relative, worktree_prefix, write_entry_path,
};

#[derive(Args)]
pub struct BlameArgs {
    #[arg(short = 'L', value_parser = line_range)]
    range: Option<RangeInclusive<usize>>,
    #[arg(long, conflicts_with = "line_porcelain")]
    porcelain: bool,
    #[arg(long)]
    line_porcelain: bool,
    #[arg(short = 's')]
    suppress_author: bool,
    #[arg(num_args = 0..=2)]
    operands: Vec<OsString>,
    #[arg(last = true)]
    path: Option<OsString>,
}

fn line_range(spec: &str) -> std::result::Result<RangeInclusive<usize>, &'static str> {
    let (first, last) = spec
        .split_once(',')
        .ok_or("use a numeric start,end range")?;
    let first = first.parse().map_err(|_| "invalid start line")?;
    let last = last.parse().map_err(|_| "invalid end line")?;
    if first == 0 || first > last {
        return Err("line ranges start at 1 and end at or after the start");
    }
    Ok(first..=last)
}

#[derive(Args)]
pub struct ReflogArgs {
    #[arg(short = 'n', long = "max-count", default_value_t = usize::MAX)]
    count: usize,
    #[arg(long)]
    oneline: bool,
    #[arg(num_args = 0..=2)]
    operands: Vec<OsString>,
}

#[derive(Args)]
pub struct ShortlogArgs {
    #[arg(short = 's')]
    summary: bool,
    #[arg(short = 'n')]
    numbered: bool,
    #[arg(short = 'e')]
    email: bool,
    #[arg(default_value = "HEAD")]
    revision: OsString,
}

#[derive(Subcommand)]
pub enum BundleCommand {
    Create {
        file: PathBuf,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        revisions: Vec<OsString>,
    },
    Verify {
        #[arg(short, long)]
        quiet: bool,
        file: PathBuf,
    },
    ListHeads {
        file: PathBuf,
        refs: Vec<OsString>,
    },
    Unbundle {
        file: PathBuf,
        refs: Vec<OsString>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ArchiveOutputFormat {
    Tar,
    #[value(name = "tar.gz", alias = "tgz")]
    TarGz,
    Zip,
}

#[derive(Args)]
pub struct ArchiveArgs {
    #[arg(long)]
    format: Option<ArchiveOutputFormat>,
    #[arg(long)]
    prefix: Option<OsString>,
    #[arg(short = 'o', long)]
    output: Option<PathBuf>,
    revision: OsString,
    paths: Vec<OsString>,
}

#[derive(Subcommand)]
pub enum BisectCommand {
    Start { revisions: Vec<OsString> },
    Good { revision: Option<OsString> },
    Bad { revision: Option<OsString> },
    Skip { revision: Option<OsString> },
    Reset { revision: Option<OsString> },
    Log,
}

pub fn run(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    let status = match command {
        Command::Blame(args) => blame(directory, out, args)?,
        Command::Reflog(args) => reflog(directory, out, args)?,
        Command::Shortlog(args) => shortlog(directory, out, args)?,
        Command::Archive(args) => archive(directory, out, args)?,
        Command::Bundle { command } => bundle(directory, out, command)?,
        Command::Bisect { command } => bisect(directory, out, command)?,
        _ => return Ok(None),
    };
    Ok(Some(status))
}

pub fn paths(repo: &Repository, directory: &Path, args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    if args.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = if repo.work_dir().is_some() {
        worktree_prefix(repo, directory)?
    } else {
        Vec::new()
    };
    args.iter()
        .map(|arg| repo_relative(&prefix, os_bytes(arg)?))
        .collect()
}

fn blame(directory: &Path, out: &mut impl Write, args: &BlameArgs) -> Result<u8> {
    let (revision, path) = match (&args.operands[..], &args.path) {
        ([], Some(path)) | ([path], None) => (None, path),
        ([revision], Some(path)) | ([revision, path], None) => (Some(os_bytes(revision)?), path),
        _ => return Err("blame requires a path and at most one revision".into()),
    };
    let repo = Repository::discover_history(directory)?;
    let normalized = paths(&repo, directory, std::slice::from_ref(path))?;
    let blame = repo.blame(revision, &normalized[0], args.range.clone())?;
    let mut output = Vec::new();
    if args.porcelain || args.line_porcelain {
        blame_porcelain(&mut output, &blame, args.line_porcelain)?;
    } else {
        blame_human(&mut output, &repo, &blame, args.suppress_author)?;
    }
    out.write_all(&output)?;
    Ok(0)
}

fn blame_porcelain(out: &mut impl Write, blame: &Blame, all_metadata: bool) -> Result<()> {
    let mut seen = HashSet::new();
    let mut group_end = 0;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    for (i, line) in blame.lines.iter().enumerate() {
        let origin = &blame.origins[line.origin];
        write!(out, "{} {} {}", origin.id, line.original, line.final_number)?;
        if i == group_end {
            group_end = i + 1;
            while let Some(next) = blame.lines.get(group_end) {
                if next.origin != line.origin || next.original != line.original + group_end - i {
                    break;
                }
                group_end += 1;
            }
            write!(out, " {}", group_end - i)?;
        }
        writeln!(out)?;
        if all_metadata || seen.insert(origin.id) {
            if let Some(data) = &origin.commit {
                let commit = Commit::parse(data, origin.id.kind())?;
                blame_person(out, "author", &commit.author)?;
                blame_person(out, "committer", &commit.committer)?;
                out.write_all(b"summary ")?;
                out.write_all(&subject(commit.message))?;
                out.write_all(b"\n")?;
            } else {
                for label in ["author", "committer"] {
                    write!(
                        out,
                        "{label} Not Committed Yet\n{label}-mail <not.committed.yet>\n{label}-time {now}\n{label}-tz +0000\n"
                    )?;
                }
                out.write_all(b"summary Version of ")?;
                out.write_all(&origin.path)?;
                out.write_all(b" from ")?;
                out.write_all(&origin.path)?;
                out.write_all(b"\n")?;
            }
            if origin.boundary {
                out.write_all(b"boundary\n")?;
            }
            if let Some((parent, path)) = &origin.previous {
                write!(out, "previous {parent} ")?;
                write_entry_path(out, path, false, false)?;
            }
            out.write_all(b"filename ")?;
            write_entry_path(out, &origin.path, false, false)?;
        }
        out.write_all(b"\t")?;
        out.write_all(&line.text)?;
        if !line.text.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn blame_person(out: &mut impl Write, label: &str, person: &Person<'_>) -> Result<()> {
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

fn blame_human(
    out: &mut impl Write,
    repo: &Repository,
    blame: &Blame,
    suppress: bool,
) -> Result<()> {
    let width = blame
        .lines
        .last()
        .map_or(1, |line| line.final_number.to_string().len());
    let show_path = blame
        .origins
        .iter()
        .map(|origin| &origin.path)
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let identities: Vec<_> = blame
        .origins
        .iter()
        .map(blame_identity)
        .collect::<Result<_>>()?;
    let author_width = identities
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    let abbreviations: Vec<_> = blame
        .origins
        .iter()
        .map(|origin| {
            if origin.id.is_null() {
                Ok("00000000".to_owned())
            } else {
                let short = repo.abbreviate(origin.id)?;
                if origin.boundary {
                    Ok(format!("^{short}"))
                } else {
                    let hex = origin.id.to_string();
                    Ok(hex[..(short.len() + 1).min(hex.len())].to_owned())
                }
            }
        })
        .collect::<std::result::Result<_, rgit_core::Error>>()?;
    for line in &blame.lines {
        let origin = &blame.origins[line.origin];
        let (name, date) = &identities[line.origin];
        write!(out, "{} ", abbreviations[line.origin])?;
        if show_path {
            out.write_all(&origin.path)?;
            out.write_all(b" ")?;
        }
        if !suppress {
            out.write_all(b"(")?;
            out.write_all(name)?;
            write!(
                out,
                "{:padding$} {date} ",
                "",
                padding = author_width - name.len()
            )?;
        }
        write!(out, "{:>width$}) ", line.final_number)?;
        out.write_all(&line.text)?;
        if !line.text.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn blame_identity(origin: &Origin) -> Result<(&[u8], String)> {
    let Some(data) = &origin.commit else {
        let person = Person {
            raw: b"",
            name: b"Not Committed Yet",
            email: b"not.committed.yet",
            seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_secs()
                .try_into()?,
            zone: "+0000",
        };
        return Ok((person.name, crate::pretty::date(&person, true)));
    };
    let commit = Commit::parse(data, origin.id.kind())?;
    Ok((
        commit.author.name,
        crate::pretty::date(&commit.author, true),
    ))
}

fn reflog(directory: &Path, out: &mut impl Write, args: &ReflogArgs) -> Result<u8> {
    let name = match &args.operands[..] {
        [] => BStr::new(b"HEAD"),
        [show] if show == "show" => BStr::new(b"HEAD"),
        [name] => os_bytes(name)?,
        [show, name] if show == "show" => os_bytes(name)?,
        _ => return Err("reflog accepts show and at most one ref".into()),
    };
    let repo = Repository::discover_history(directory)?;
    let (name, rows) = repo.reflog(name, args.count)?;
    let mut output = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        write!(output, "{} ", repo.abbreviate(row.new)?)?;
        output.write_all(&name)?;
        write!(output, "@{{{index}}}: ")?;
        output.write_all(&row.message)?;
        output.push(b'\n');
    }
    out.write_all(&output)?;
    Ok(0)
}

fn shortlog(directory: &Path, out: &mut impl Write, args: &ShortlogArgs) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    for summary in repo.shortlog(
        os_bytes(&args.revision)?,
        args.email,
        args.numbered,
        args.summary,
    )? {
        if args.summary {
            write!(out, "{:6}\t", summary.count)?;
            out.write_all(&summary.author)?;
            out.write_all(b"\n")?;
        } else {
            out.write_all(&summary.author)?;
            writeln!(out, " ({}):", summary.count)?;
            for subject in summary.subjects {
                out.write_all(b"      ")?;
                out.write_all(&subject)?;
                out.write_all(b"\n")?;
            }
            writeln!(out)?;
        }
    }
    Ok(0)
}

fn archive(directory: &Path, out: &mut impl Write, args: &ArchiveArgs) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let format = match args.format {
        Some(ArchiveOutputFormat::Tar) => ArchiveFormat::Tar,
        Some(ArchiveOutputFormat::TarGz) => ArchiveFormat::TarGz,
        Some(ArchiveOutputFormat::Zip) => ArchiveFormat::Zip,
        None if args
            .output
            .as_ref()
            .and_then(|path| path.extension())
            .is_some_and(|ext| ext == "zip") =>
        {
            ArchiveFormat::Zip
        }
        None if args.output.as_ref().is_some_and(|path| {
            path.to_string_lossy().ends_with(".tar.gz")
                || path.extension().is_some_and(|ext| ext == "tgz")
        }) =>
        {
            ArchiveFormat::TarGz
        }
        None => ArchiveFormat::Tar,
    };
    let prefix = args
        .prefix
        .as_deref()
        .map(os_bytes)
        .transpose()?
        .unwrap_or(BStr::new(b""));
    let bytes = repo.archive(
        os_bytes(&args.revision)?,
        prefix,
        &paths(&repo, directory, &args.paths)?,
        format,
    )?;
    if let Some(path) = &args.output {
        publish_interchange_file(&directory.join(path), &bytes)?;
    } else {
        out.write_all(&bytes)?;
    }
    Ok(0)
}

fn bundle(directory: &Path, out: &mut impl Write, command: &BundleCommand) -> Result<u8> {
    let (header, refs) = match command {
        BundleCommand::ListHeads { file, refs } => (
            BundleHeader::read(&mut File::open(directory.join(file))?)?,
            bytes(refs)?,
        ),
        BundleCommand::Create { file, revisions } => {
            let repo = Repository::discover_history(directory)?;
            let revisions = bytes(revisions)?;
            let bundle = repo.create_bundle(&revisions)?;
            if file.as_os_str() == "-" {
                out.write_all(&bundle)?;
            } else {
                publish_interchange_file(&directory.join(file), &bundle)?;
            }
            return Ok(0);
        }
        BundleCommand::Verify { file, quiet } => {
            let repo = Repository::discover_history(directory)?;
            let header = repo.verify_bundle(File::open(directory.join(file))?)?;
            if *quiet {
                return Ok(0);
            }
            writeln!(
                out,
                "The bundle contains these {} refs:",
                header.heads.len()
            )?;
            for head in &header.heads {
                write!(out, "{} ", head.id)?;
                out.write_all(&head.name)?;
                writeln!(out)?;
            }
            if header.prerequisites.is_empty() {
                writeln!(out, "The bundle records a complete history.")?;
            } else {
                writeln!(
                    out,
                    "The bundle requires these {} refs:",
                    header.prerequisites.len()
                )?;
                for id in header.prerequisites {
                    writeln!(out, "{id}")?;
                }
            }
            return Ok(0);
        }
        BundleCommand::Unbundle { file, refs } => {
            let refs = bytes(refs)?;
            let repo = Repository::discover_history(directory)?;
            (repo.unbundle(File::open(directory.join(file))?)?, refs)
        }
    };
    for head in header
        .heads
        .into_iter()
        .filter(|head| refs.is_empty() || refs.contains(&head.name))
    {
        write!(out, "{} ", head.id)?;
        out.write_all(&head.name)?;
        writeln!(out)?;
    }
    Ok(0)
}

fn bisect(directory: &Path, out: &mut impl Write, command: &BisectCommand) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let revisions;
    let action = match command {
        BisectCommand::Start { revisions: args } => {
            revisions = bytes(args)?;
            BisectAction::Start(&revisions)
        }
        BisectCommand::Good { revision } => {
            BisectAction::Mark(BisectMark::Good, optional_bytes(revision)?)
        }
        BisectCommand::Bad { revision } => {
            BisectAction::Mark(BisectMark::Bad, optional_bytes(revision)?)
        }
        BisectCommand::Skip { revision } => {
            BisectAction::Mark(BisectMark::Skip, optional_bytes(revision)?)
        }
        BisectCommand::Reset { revision } => BisectAction::Reset(optional_bytes(revision)?),
        BisectCommand::Log => {
            out.write_all(&repo.bisect_log()?)?;
            return Ok(0);
        }
    };
    match repo.bisect(action)? {
        BisectOutcome::Waiting => {
            writeln!(out, "Bisecting: waiting for both good and bad commits")?
        }
        BisectOutcome::Testing { id, subject } => {
            write!(out, "[{id}] ")?;
            out.write_all(&subject)?;
            writeln!(out)?;
        }
        BisectOutcome::Found { id, subject } => {
            writeln!(out, "{id} is the first 'bad' commit")?;
            out.write_all(&subject)?;
            writeln!(out)?;
        }
        BisectOutcome::Ambiguous(ids) => {
            writeln!(out, "The first bad commit could be any of:")?;
            for id in ids {
                writeln!(out, "{id}")?;
            }
            return Ok(2);
        }
        BisectOutcome::Reset => {}
        BisectOutcome::Recovered => writeln!(out, "Recovered the interrupted bisect transition.")?,
    }
    Ok(0)
}

fn bytes(args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    args.iter()
        .map(|value| os_bytes(value).map(|bytes| bytes.to_vec()))
        .collect()
}

fn optional_bytes(value: &Option<OsString>) -> Result<Option<&[u8]>> {
    value
        .as_ref()
        .map(|value| os_bytes(value).map(AsRef::as_ref))
        .transpose()
}
