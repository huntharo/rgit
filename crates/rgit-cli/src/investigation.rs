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
    mailmap::Mailmap,
    shortlog::{Group, ShortlogOptions},
    trailers,
    write::{BisectAction, BisectOutcome, BisectTerms, publish_interchange_file},
};

use crate::{
    Command, Result, external_git, os_bytes, pretty::subject, repo_relative, worktree_prefix,
    write_entry_path,
};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum InvestigationCommand {
    /// Trace lines to the commits that introduced them.
    Blame(Box<BlameArgs>),
    /// Search history for the first bad commit.
    Bisect {
        #[command(subcommand)]
        command: BisectCommand,
    },
    /// Show a reference's updates, newest first.
    Reflog(Box<ReflogArgs>),
    /// Summarize commits by author.
    Shortlog(Box<ShortlogArgs>),
    /// Exchange native Git bundles.
    Bundle {
        #[command(subcommand)]
        command: Box<BundleCommand>,
    },
    /// Export a committed tree as tar or gzip-compressed tar.
    Archive(Box<ArchiveArgs>),
}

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
    #[arg(long, overrides_with = "no_mailmap")]
    mailmap: bool,
    #[arg(long, overrides_with = "mailmap")]
    no_mailmap: bool,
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
    #[arg(long)]
    expire: Option<String>,
    #[arg(long)]
    expire_unreachable: Option<String>,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    stale_fix: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    rewrite: bool,
    #[arg(long)]
    updateref: bool,
    #[arg(long)]
    verbose: bool,
    operands: Vec<OsString>,
}

#[derive(Args)]
pub struct ShortlogArgs {
    #[arg(short = 's', long)]
    summary: bool,
    #[arg(short = 'n', long)]
    numbered: bool,
    #[arg(short = 'e', long)]
    email: bool,
    #[arg(short = 'c', long)]
    committer: bool,
    #[arg(long = "group")]
    groups: Vec<OsString>,
    #[arg(long, overrides_with = "no_mailmap")]
    mailmap: bool,
    #[arg(long, overrides_with = "mailmap")]
    no_mailmap: bool,
    revisions: Vec<OsString>,
}

#[derive(Subcommand)]
pub enum BundleCommand {
    Create {
        #[arg(long, value_name = "VERSION")]
        version: Option<u8>,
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
    remote: Option<OsString>,
    #[arg(long, requires = "remote")]
    exec: Option<OsString>,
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
    Start(Box<BisectStart>),
    Good {
        revision: Option<OsString>,
    },
    Bad {
        revision: Option<OsString>,
    },
    Skip {
        revision: Option<OsString>,
    },
    Reset {
        revision: Option<OsString>,
    },
    Log,
    Terms(Box<BisectTermsArgs>),
    Run(Box<BisectRun>),
    #[command(external_subcommand)]
    Mark(Vec<OsString>),
}

#[derive(Args)]
pub struct BisectStart {
    #[arg(long, alias = "term-good")]
    term_old: Option<OsString>,
    #[arg(long, alias = "term-bad")]
    term_new: Option<OsString>,
    revisions: Vec<OsString>,
}

#[derive(Args)]
pub struct BisectTermsArgs {
    #[arg(long, alias = "term-old", conflicts_with = "term_bad")]
    term_good: bool,
    #[arg(long, alias = "term-new")]
    term_bad: bool,
}

#[derive(Args)]
pub struct BisectRun {
    #[arg(required = true, trailing_var_arg = true, num_args = 1..)]
    command: Vec<OsString>,
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::Investigation(action) = command else {
        return Ok(None);
    };
    let status = match action {
        InvestigationCommand::Blame(args) => blame(directory, overrides, out, args)?,
        InvestigationCommand::Reflog(args) => reflog(directory, overrides, out, args)?,
        InvestigationCommand::Shortlog(args) => shortlog(directory, overrides, out, args)?,
        InvestigationCommand::Archive(args) => archive(directory, overrides, out, args)?,
        InvestigationCommand::Bundle { command } => bundle(directory, out, command)?,
        InvestigationCommand::Bisect { command } => bisect(directory, overrides, out, command)?,
    };
    Ok(Some(status))
}

/// Pathspec operands (globs and magic) resolved for diff-style commands.
pub fn pathspecs(repo: &Repository, directory: &Path, args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    if args.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = if repo.work_dir().is_some() {
        worktree_prefix(repo, directory)?
    } else {
        Vec::new()
    };
    crate::pathspec_arguments(repo, &prefix, args)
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

fn blame(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &BlameArgs,
) -> Result<u8> {
    let (revision, path) = match (&args.operands[..], &args.path) {
        ([], Some(path)) | ([path], None) => (None, path),
        ([revision], Some(path)) | ([revision, path], None) => (Some(os_bytes(revision)?), path),
        _ => return Err("blame requires a path and at most one revision".into()),
    };
    let repo = Repository::discover_history(directory)?;
    let normalized = paths(&repo, directory, std::slice::from_ref(path))?;
    let blame = repo.blame(revision, &normalized[0], args.range.clone())?;
    let mailmap = Mailmap::from_config(&repo, directory, overrides, Some(!args.no_mailmap), None)?;
    let mut output = Vec::new();
    if args.porcelain || args.line_porcelain {
        blame_porcelain(&mut output, &blame, &mailmap, args.line_porcelain)?;
    } else {
        blame_human(&mut output, &repo, &blame, &mailmap, args.suppress_author)?;
    }
    out.write_all(&output)?;
    Ok(0)
}

fn blame_porcelain(
    out: &mut impl Write,
    blame: &Blame,
    mailmap: &Mailmap,
    all_metadata: bool,
) -> Result<()> {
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
                blame_person(out, "author", &mailmap.map_person(&commit.author))?;
                blame_person(out, "committer", &mailmap.map_person(&commit.committer))?;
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
    mailmap: &Mailmap,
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
        .map(|origin| blame_identity(origin, mailmap))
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

fn blame_identity<'a>(origin: &'a Origin, mailmap: &'a Mailmap) -> Result<(&'a [u8], String)> {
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
        mailmap.map_person(&commit.author).name,
        crate::pretty::date(&commit.author, true),
    ))
}

fn reflog(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ReflogArgs,
) -> Result<u8> {
    if args
        .operands
        .first()
        .is_some_and(|action| action == "expire")
    {
        return expire_reflogs(directory, overrides, out, args);
    }
    if args.expire.is_some()
        || args.expire_unreachable.is_some()
        || args.all
        || args.stale_fix
        || args.dry_run
        || args.rewrite
        || args.updateref
        || args.verbose
    {
        return Err("reflog expiry options require reflog expire".into());
    }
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

fn expire_reflogs(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ReflogArgs,
) -> Result<u8> {
    use rgit_core::write::reflog_expire::{ExpireOptions, Expiry, Retention};

    if args.count != usize::MAX || args.oneline {
        return Err("reflog show options cannot be used with expire".into());
    }
    let repo = Repository::discover_history(directory)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let parse = |value: &str| Expiry::parse(value, now);
    let mut options = ExpireOptions {
        now,
        expiry: Retention {
            expire: args.expire.as_deref().map(parse).transpose()?,
            unreachable: args.expire_unreachable.as_deref().map(parse).transpose()?,
        },
        all: args.all,
        dry_run: args.dry_run,
        stale_fix: args.stale_fix,
        rewrite: args.rewrite,
        update_ref: args.updateref,
        verbose: args.verbose,
        ..ExpireOptions::default()
    };
    for setting in repo.config_stack(directory, None, true, overrides)? {
        let entry = setting.entry;
        if entry.section.as_ref() != b"gc"
            || !matches!(
                entry.name.as_slice(),
                b"reflogexpire" | b"reflogexpireunreachable"
            )
        {
            continue;
        }
        let value = entry
            .value
            .as_deref()
            .ok_or("reflog expiry config requires a value")?;
        let time = parse(std::str::from_utf8(value)?)?;
        let config = if let Some(pattern) = entry.subsection {
            let index = options
                .scoped
                .iter()
                .position(|(other, _)| other.as_slice() == pattern.as_ref())
                .unwrap_or_else(|| {
                    options
                        .scoped
                        .push((pattern.to_vec(), Retention::default()));
                    options.scoped.len() - 1
                });
            &mut options.scoped[index].1
        } else {
            &mut options.configured
        };
        if entry.name == b"reflogexpire" {
            config.expire = Some(time);
        } else {
            config.unreachable = Some(time);
        }
    }
    let names = crate::metadata_cli::bytes(&args.operands[1..])?;
    for row in repo.expire_reflogs(&names, &options)? {
        let prefix: &[u8] = if row.keep {
            b"keep "
        } else if args.dry_run && row.all {
            b"would prune "
        } else {
            b"prune "
        };
        out.write_all(prefix)?;
        out.write_all(&row.message)?;
        writeln!(out)?;
    }
    Ok(0)
}

fn shortlog(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ShortlogArgs,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let mut groups = Vec::new();
    if args.committer {
        groups.push(Group::Committer);
    }
    let supplied = crate::metadata_cli::bytes(&args.groups)?;
    for group in supplied {
        let group: &[u8] = group.as_ref();
        groups.push(match group {
            b"author" => Group::Author,
            b"committer" => Group::Committer,
            other if other.starts_with(b"trailer:") && other.len() > b"trailer:".len() => {
                Group::Trailer(&other[b"trailer:".len()..])
            }
            _ => return Err("shortlog --group requires author, committer or trailer:<key>".into()),
        });
    }
    let options = ShortlogOptions {
        include_email: args.email,
        by_count: args.numbered,
        summary_only: args.summary,
        groups: &groups,
    };
    let config = if groups
        .iter()
        .any(|group| matches!(group, Group::Trailer(_)))
    {
        trailers::Config::load(Some(&repo), directory, overrides)?
    } else {
        trailers::Config::default()
    };
    let mailmap = Mailmap::from_config(&repo, directory, overrides, Some(!args.no_mailmap), None)?;
    for summary in repo.shortlog_grouped(
        &crate::metadata_cli::bytes(&args.revisions)?,
        &options,
        &mailmap,
        &config,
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

fn archive(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ArchiveArgs,
) -> Result<u8> {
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
    let revision = os_bytes(&args.revision)?;
    let bytes = if let Some(remote) = &args.remote {
        let repo = crate::external_git::discover(directory)?;
        let options = crate::transport_options(directory, Some(overrides))?;
        let format = match format {
            ArchiveFormat::Tar => b"--format=tar".as_slice(),
            ArchiveFormat::TarGz => b"--format=tar.gz",
            ArchiveFormat::Zip => b"--format=zip",
        };
        let prefix = [b"--prefix=".as_slice(), prefix.as_ref()].concat();
        let mut request = vec![format, prefix.as_slice(), b"--", revision.as_ref()];
        for path in &args.paths {
            request.push(os_bytes(path)?.as_ref());
        }
        rgit_core::transport::server::archive_remote(
            repo.as_ref(),
            os_bytes(remote)?.as_ref(),
            args.exec
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref),
            &request,
            &options,
        )?
    } else {
        let repo = Repository::discover_history(directory)?;
        repo.archive(
            revision,
            prefix,
            &paths(&repo, directory, &args.paths)?,
            format,
        )?
    };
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
        BundleCommand::Create {
            version,
            file,
            revisions,
        } => {
            let repo = Repository::discover_history(directory)?;
            let revisions = bytes(revisions)?;
            let bundle = repo.create_bundle_version(&revisions, *version)?;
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
            eprintln!("{} is okay", file.display());
            if *quiet {
                return Ok(0);
            }
            if header.heads.len() == 1 {
                writeln!(out, "The bundle contains this ref:")?;
            } else {
                writeln!(
                    out,
                    "The bundle contains these {} refs:",
                    header.heads.len()
                )?;
            }
            for head in &header.heads {
                write!(out, "{} ", head.id)?;
                out.write_all(&head.name)?;
                writeln!(out)?;
            }
            if header.prerequisites.is_empty() {
                writeln!(out, "The bundle records a complete history.")?;
            } else {
                if header.prerequisites.len() == 1 {
                    writeln!(out, "The bundle requires this ref:")?;
                } else {
                    writeln!(
                        out,
                        "The bundle requires these {} refs:",
                        header.prerequisites.len()
                    )?;
                }
                for id in &header.prerequisites {
                    writeln!(out, "{id} ")?;
                }
            }
            writeln!(
                out,
                "The bundle uses this hash algorithm: {}",
                header.object_format()
            )?;
            if let Some(filter) = header.filter() {
                writeln!(out, "The bundle uses this filter: {filter}")?;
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

fn bisect(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    command: &BisectCommand,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let revisions;
    let terms;
    let action = match command {
        BisectCommand::Start(args) => {
            revisions = bytes(&args.revisions)?;
            if args.term_old.is_some() || args.term_new.is_some() {
                terms = BisectTerms::new(
                    optional_bytes(&args.term_old)?.unwrap_or(b"good"),
                    optional_bytes(&args.term_new)?.unwrap_or(b"bad"),
                )?;
                BisectAction::StartWithTerms(&revisions, &terms)
            } else {
                BisectAction::Start(&revisions)
            }
        }
        BisectCommand::Good { revision } => {
            BisectAction::MarkTerm(b"good", optional_bytes(revision)?)
        }
        BisectCommand::Bad { revision } => {
            BisectAction::MarkTerm(b"bad", optional_bytes(revision)?)
        }
        BisectCommand::Skip { revision } => {
            BisectAction::MarkTerm(b"skip", optional_bytes(revision)?)
        }
        BisectCommand::Mark(args) => match args.as_slice() {
            [term] => BisectAction::MarkTerm(os_bytes(term)?, None),
            [term, revision] => BisectAction::MarkTerm(os_bytes(term)?, Some(os_bytes(revision)?)),
            _ => return Err("bisect marking takes one term and up to one revision".into()),
        },
        BisectCommand::Reset { revision } => BisectAction::Reset(optional_bytes(revision)?),
        BisectCommand::Log => {
            out.write_all(&repo.bisect_log()?)?;
            return Ok(0);
        }
        BisectCommand::Terms(args) => {
            let terms = match repo.bisect_terms() {
                Err(rgit_core::Error::UnsupportedCapability("no bisect terms defined")) => {
                    eprintln!("error: no terms defined");
                    return Ok(1);
                }
                other => other?,
            };
            if args.term_good || args.term_bad {
                out.write_all(if args.term_good {
                    terms.old()
                } else {
                    terms.new_term()
                })?;
                writeln!(out)?;
            } else {
                out.write_all(b"Your current terms are '")?;
                out.write_all(terms.old())?;
                out.write_all(b"' for the old state\nand '")?;
                out.write_all(terms.new_term())?;
                out.write_all(b"' for the new state.\n")?;
            }
            return Ok(0);
        }
        BisectCommand::Run(args) => {
            let settings = external_git::settings(directory, Some(&repo), overrides)?;
            let mut runner =
                external_git::BisectLauncher::new(&repo, &settings, overrides, &args.command, out)?;
            let outcome = repo.bisect_run(&mut runner)?;
            return print_bisect(&repo, out, outcome);
        }
    };
    print_bisect(&repo, out, repo.bisect(action)?)
}

fn print_bisect(repo: &Repository, out: &mut impl Write, outcome: BisectOutcome) -> Result<u8> {
    match outcome {
        BisectOutcome::Waiting => {
            writeln!(out, "Bisecting: waiting for both good and bad commits")?
        }
        BisectOutcome::Testing { id, subject } => {
            write!(out, "[{id}] ")?;
            out.write_all(&subject)?;
            writeln!(out)?;
        }
        BisectOutcome::Found { id, subject } => {
            write!(out, "{id} is the first '")?;
            out.write_all(repo.bisect_terms()?.new_term())?;
            writeln!(out, "' commit")?;
            out.write_all(&subject)?;
            writeln!(out)?;
        }
        BisectOutcome::Ambiguous(ids) => {
            out.write_all(b"The first '")?;
            out.write_all(repo.bisect_terms()?.new_term())?;
            out.write_all(b"' commit could be any of:\n")?;
            for id in ids {
                writeln!(out, "{id}")?;
            }
            return Ok(2);
        }
        BisectOutcome::Stopped(code) => {
            eprintln!("error: bisect run stopped with exit code {code}");
            return Ok(if code >= 128 {
                (code as u8).wrapping_neg()
            } else {
                128
            });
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
