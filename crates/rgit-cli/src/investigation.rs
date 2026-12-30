use std::{
    ffi::OsString,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{Args, Subcommand, ValueEnum};
use rgit_core::{
    BStr, Repository,
    archive::{ArchiveFormat, ArchiveOptions},
    bundle::BundleHeader,
    mailmap::Mailmap,
    shortlog::{Group, ShortlogOptions},
    trailers,
    write::{BisectAction, BisectOutcome, publish_interchange_file},
};

use crate::{Command, Result, external_git, os_bytes, repo_relative, worktree_prefix};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum InvestigationCommand {
    /// Trace lines to the commits that introduced them.
    Blame(Box<crate::blame_cli::BlameArgs>),
    /// Search history for the first bad commit.
    Bisect {
        #[command(subcommand)]
        command: Box<BisectCommand>,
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
pub struct ReflogArgs {
    #[arg(long)]
    date: Option<String>,
    #[arg(short = 'n', long = "max-count", default_value_t = usize::MAX)]
    count: usize,
    #[arg(long)]
    oneline: bool,
    #[arg(long, visible_alias = "pretty", action = clap::ArgAction::Append)]
    format: Vec<String>,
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
#[group(skip)]
struct ShortlogRevArgs {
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
    #[arg(long, overrides_with = "no_merges")]
    merges: bool,
    #[arg(long, overrides_with = "merges")]
    no_merges: bool,
    #[arg(long, default_value_t = 0)]
    skip: usize,
    #[arg(long)]
    reverse: bool,
    #[arg(long, visible_alias = "after", value_name = "DATE")]
    since: Option<String>,
    #[arg(long, visible_alias = "before", value_name = "DATE")]
    until: Option<String>,
    #[arg(long, value_name = "PATTERN")]
    author: Vec<OsString>,
    #[arg(long, value_name = "PATTERN")]
    grep: Vec<OsString>,
}

#[derive(Args)]
pub struct ShortlogArgs {
    #[arg(long)]
    max_count: Option<usize>,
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
    #[command(flatten)]
    walk: Box<ShortlogRevArgs>,
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub enum BundleCommand {
    Create {
        #[command(flatten)]
        _quiet: crate::shared_args::QuietArg,
        #[arg(long, value_name = "VERSION")]
        version: Option<u8>,
        file: PathBuf,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        revisions: Vec<OsString>,
    },
    Verify {
        #[command(flatten)]
        quiet: crate::shared_args::QuietArg,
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
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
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
    #[arg(long)]
    worktree_attributes: bool,
    revision: OsString,
    paths: Vec<OsString>,
}

#[derive(Subcommand)]
#[command(defer = true)]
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
    Replay {
        file: PathBuf,
    },
    Terms(Box<BisectTermsArgs>),
    Run(Box<BisectRun>),
    #[command(external_subcommand)]
    Mark(Vec<OsString>),
}

/// `bisect start` keeps its raw words: the core parses `--term-old=`,
/// `--term-new=`, `--no-checkout`, `--first-parent`, revisions and
/// `-- <pathspec>...`, and logs them in the order given.
#[derive(Args)]
pub struct BisectStart {
    #[arg(num_args = 0.., allow_hyphen_values = true, trailing_var_arg = true)]
    args: Vec<OsString>,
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
        InvestigationCommand::Blame(args) => {
            crate::blame_cli::blame(directory, overrides, out, args)?
        }
        InvestigationCommand::Reflog(args) => reflog(directory, overrides, out, args)?,
        InvestigationCommand::Shortlog(args) => shortlog(directory, overrides, out, args)?,
        InvestigationCommand::Archive(args) => archive(directory, overrides, out, args)?,
        InvestigationCommand::Bundle { command } => match bundle(directory, out, command) {
            Err(error)
                if matches!(error.downcast_ref::<rgit_core::Error>(),
                Some(rgit_core::Error::Other(cause)) if cause.is::<rgit_core::bundle::CapabilityError>()) =>
            {
                diagnostic!("error: {error}");
                1
            }
            result => result?,
        },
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

fn reflog(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ReflogArgs,
) -> Result<u8> {
    if args
        .operands
        .first()
        .is_some_and(|action| action == "expire" || action == "delete")
    {
        if args.date.is_some() {
            return Err("--date requires reflog show".into());
        }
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
    if args.date.is_some()
        && args
            .operands
            .first()
            .is_some_and(|action| action == "exists" || action == "write")
    {
        return Err("--date requires reflog show".into());
    }
    match &args.operands[..] {
        [verb, name] if verb == "exists" => {
            let repo = Repository::discover_history(directory)?;
            return Ok(u8::from(!repo.reflog_exists(os_bytes(name)?)?));
        }
        [verb, name, old, new, message] if verb == "write" => {
            let repo = Repository::discover_scripting(directory)?;
            repo.write_reflog(
                os_bytes(name)?,
                rgit_core::ObjectId::from_hex(os_bytes(old)?)?,
                rgit_core::ObjectId::from_hex(os_bytes(new)?)?,
                &rgit_core::write::RefLog {
                    committer: crate::plumbing_cli::ref_committer(&repo)?,
                    message: os_bytes(message)?.to_vec(),
                },
            )?;
            return Ok(0);
        }
        [verb, ..] if verb == "exists" || verb == "write" => {
            diagnostic!(
                "error: wrong number of arguments for reflog {}",
                verb.to_string_lossy()
            );
            return Ok(129);
        }
        _ => {}
    }
    let name = match &args.operands[..] {
        [] => BStr::new(b"HEAD"),
        [show] if show == "show" => BStr::new(b"HEAD"),
        [name] => os_bytes(name)?,
        [show, name] if show == "show" => os_bytes(name)?,
        _ => return Err("reflog accepts show and at most one ref".into()),
    };
    let repo = Repository::discover_history(directory)?;
    let pretty =
        crate::pretty::PrettyArgs::for_reflog(args.format.clone(), args.oneline, args.date.clone());
    let format = pretty.format(&repo, directory, overrides, false)?;
    let options = rgit_core::rev_list::RevListOptions {
        max_count: Some(args.count),
        ..Default::default()
    };
    crate::pretty::reflog(out, &format, name, &options, None)?;
    Ok(0)
}

pub(crate) fn reflog_selector(input: &BStr) -> Option<(&BStr, usize)> {
    let bytes: &[u8] = input.as_ref();
    let at = bytes.windows(2).rposition(|w| w == b"@{")?;
    let digits = bytes[at + 2..].strip_suffix(b"}")?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let index = std::str::from_utf8(digits).ok()?.parse().ok()?;
    let name = if at == 0 { b"HEAD" } else { &bytes[..at] };
    Some((BStr::new(name), index))
}

fn expire_reflogs(
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    args: &ReflogArgs,
) -> Result<u8> {
    use rgit_core::write::reflog_expire::{ExpireOptions, Expiry, Retention};

    if args.count != usize::MAX || args.oneline || !args.format.is_empty() {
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
    let names = crate::metadata_cli::bytes(&args.operands[1..])?;
    let delete = args.operands[0] == "delete";
    let mut decisions = Vec::new();
    if delete {
        if args.all || args.stale_fix || args.expire.is_some() || args.expire_unreachable.is_some()
        {
            return Err("expiry policy cannot be used with reflog delete".into());
        }
        if names.is_empty() {
            diagnostic!("error: no reflog specified to delete");
            return Ok(255);
        }
        let mut selectors = Vec::new();
        for name in names {
            let Some((reference, ordinal)) = reflog_selector(name) else {
                diagnostic!("error: not a reflog: {name}");
                return Ok(255);
            };
            selectors.push((name, reference, ordinal));
        }
        for (name, reference, ordinal) in selectors {
            match repo.delete_reflog_entry(reference, ordinal, &options) {
                Ok(rows) => decisions.extend(rows),
                Err(rgit_core::Error::InvalidRefName(_)) => {
                    diagnostic!("error: no reflog for '{name}'");
                    return Ok(255);
                }
                Err(error) => return Err(error.into()),
            }
        }
    } else {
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
        decisions = repo.expire_reflogs(&names, &options)?;
    }
    for row in decisions {
        let prefix: &[u8] = if row.keep {
            b"keep "
        } else if args.dry_run && (delete || row.all) {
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
    // Git's shortlog diagnoses both revision and grouping mailmap
    // lookups. Reuse a single snapshot for both.
    for _ in 0..2 {
        crate::metadata_cli::report_mailmap_link(&mailmap);
    }
    let paths = pathspecs(&repo, directory, &args.paths)?;
    let walk = rgit_core::rev_list::RevListOptions {
        all: args.walk.all,
        branches: args.walk.branches,
        tags: args.walk.tags,
        remotes: args.walk.remotes,
        first_parent: args.walk.first_parent,
        merges: args.walk.merges,
        no_merges: args.walk.no_merges,
        max_count: args.max_count,
        skip: args.walk.skip,
        reverse: args.walk.reverse,
        paths,
        ..Default::default()
    };
    let filters = if args.walk.since.is_some()
        || args.walk.until.is_some()
        || !args.walk.author.is_empty()
        || !args.walk.grep.is_empty()
    {
        Some(rgit_core::history_filter::FilterOptions {
            author: args
                .walk
                .author
                .iter()
                .map(|a| Ok(os_bytes(a)?.to_vec()))
                .collect::<Result<Vec<_>>>()?,
            grep: args
                .walk
                .grep
                .iter()
                .map(|g| Ok(os_bytes(g)?.to_vec()))
                .collect::<Result<Vec<_>>>()?,
            since: args
                .walk
                .since
                .as_deref()
                .map(crate::history_cli::history_date)
                .transpose()?,
            until: args
                .walk
                .until
                .as_deref()
                .map(crate::history_cli::history_date)
                .transpose()?,
            ..Default::default()
        })
    } else {
        None
    };
    for summary in repo.shortlog_with_options(
        &crate::metadata_cli::bytes(&args.revisions)?,
        &options,
        &walk,
        filters.as_ref(),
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
        let mut request = vec![format, prefix.as_slice()];
        if args.worktree_attributes {
            request.push(b"--worktree-attributes".as_slice());
        }
        request.extend([b"--".as_slice(), revision.as_ref()]);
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
        let paths = paths(&repo, directory, &args.paths)?;
        let options = ArchiveOptions {
            worktree_attributes: args.worktree_attributes,
            user_umask: crate::STARTUP_UMASK.get().copied(),
        };
        if args.verbose.is_verbose() {
            let walk = repo.list_tree(
                revision,
                &rgit_core::TreeSelection {
                    recursive: true,
                    directories_only: false,
                    include_directories: true,
                    long: false,
                },
                &paths,
            )?;
            let mut stderr = crate::runner::Stderr;
            if !prefix.is_empty() {
                stderr.write_all(prefix.as_ref())?;
                stderr.write_all(b"\n")?;
            }
            for row in &walk {
                stderr.write_all(prefix.as_ref())?;
                stderr.write_all(&row.path)?;
                if row.kind == rgit_core::ObjectKind::Tree {
                    stderr.write_all(b"/")?;
                }
                stderr.write_all(b"\n")?;
            }
        }
        if let Some(path) = &args.output {
            repo.archive_to_file(
                revision,
                prefix,
                &paths,
                format,
                options,
                &directory.join(path),
            )?;
        } else {
            // Coalesce small headers and discard buffered bytes on early errors.
            let mut stream = std::io::BufWriter::with_capacity(64 * 1024, out);
            let result = repo.archive_into(revision, prefix, &paths, format, options, &mut stream);
            if result.is_ok() {
                stream.flush()?;
            }
            let _ = stream.into_parts();
            crate::stdout_result(result)?;
        }
        return Ok(0);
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
            _quiet: _,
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
            diagnostic!("{} is okay", file.display());
            if quiet.is_quiet() {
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
    let words;
    let action = match command {
        BisectCommand::Start(args) => {
            words = bytes(&args.args)?;
            // Pathspecs are stored verbatim and read from the top level.
            if words.iter().any(|word| word == b"--")
                && !crate::worktree_prefix(&repo, directory)?.is_empty()
            {
                return Err("bisect pathspecs must be given from the top of the worktree".into());
            }
            BisectAction::StartArgs(&words)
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
        BisectCommand::Replay { file } => {
            let script = std::fs::read(directory.join(file))
                .map_err(|error| format!("cannot read file '{}': {error}", file.display()))?;
            let mut status = 0;
            for outcome in repo.bisect_replay(&script)? {
                status = print_bisect(&repo, out, outcome)?;
            }
            return Ok(status);
        }
        BisectCommand::Terms(args) => {
            let terms = match repo.bisect_terms() {
                Err(rgit_core::Error::UnsupportedCapability("no bisect terms defined")) => {
                    diagnostic!("error: no terms defined");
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
            diagnostic!("error: bisect run stopped with exit code {code}");
            return Ok(if code >= 128 {
                (code as u8).wrapping_neg()
            } else {
                128
            });
        }
        BisectOutcome::NoTestable => {
            out.write_all(
                b"No testable commit found.\nMaybe you started with bad path arguments?\n",
            )?;
            return Ok(4);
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
