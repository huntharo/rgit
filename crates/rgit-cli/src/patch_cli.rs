use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    Repository,
    log_show::{Commit, CommitDiff},
    patch_exchange::{self, FilePatch, MailPatch},
    write::{AmAction, ApplyTarget, publish_interchange_file},
};

use crate::{Command, Result, os_bytes, pretty, worktree_prefix, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum PatchCommand {
    Apply(Box<Apply>),
    FormatPatch(Box<FormatPatch>),
    Am(Box<Am>),
}

const LIMIT: u64 = 128 * 1024 * 1024;

pub(crate) fn interactive(
    repo: &Repository,
    directory: &Path,
    paths: &[OsString],
    source: rgit_core::DiffSource<'_>,
    target: ApplyTarget,
    reverse: bool,
    out: &mut impl Write,
) -> Result<()> {
    let prefix = worktree_prefix(repo, directory)?;
    let mut paths = crate::ergonomics_cli::path_arguments(&prefix, paths)?;
    if paths.is_empty() && !prefix.is_empty() {
        paths.push(prefix);
    }
    repo.interactive_patch(
        source,
        &paths,
        target,
        reverse,
        &mut io::stdin().lock(),
        out,
    )?;
    Ok(())
}

#[derive(Args)]
pub struct Apply {
    #[arg(long)]
    check: bool,
    #[arg(long)]
    stat: bool,
    #[arg(long)]
    numstat: bool,
    #[arg(long, conflicts_with = "cached")]
    index: bool,
    #[arg(long)]
    cached: bool,
    #[arg(short = 'R', long)]
    reverse: bool,
    #[arg(short = 'p', default_value_t = 1)]
    strip: usize,
    files: Vec<PathBuf>,
}

#[derive(Args)]
pub struct FormatPatch {
    #[arg(short = 'o', long = "output-directory", conflicts_with = "stdout")]
    output: Option<PathBuf>,
    #[arg(long)]
    stdout: bool,
    #[arg(short = 'n')]
    count: Option<usize>,
    revision: Option<OsString>,
}

#[derive(Args)]
pub struct Am {
    #[arg(short = 'n', long)]
    no_verify: bool,
    #[arg(long = "continue", conflicts_with_all = ["skip", "abort", "files"])]
    resume: bool,
    #[arg(long, conflicts_with_all = ["abort", "files"])]
    skip: bool,
    #[arg(long, conflicts_with = "files")]
    abort: bool,
    files: Vec<PathBuf>,
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::Patch(action) = command else {
        return Ok(None);
    };
    match action {
        PatchCommand::Apply(args) => apply(directory, args, out)?,
        PatchCommand::FormatPatch(args) => format_patch(directory, args, out)?,
        PatchCommand::Am(args) => am(directory, args, overrides)?,
    }
    Ok(Some(0))
}

fn sources(directory: &Path, files: &[PathBuf]) -> Result<Vec<Vec<u8>>> {
    let mut total = 0;
    let mut sources = Vec::new();
    let stdin = [PathBuf::from("-")];
    for file in if files.is_empty() { &stdin[..] } else { files } {
        let mut data = Vec::new();
        let limit = LIMIT - total + 1;
        if file == Path::new("-") {
            io::stdin().lock().take(limit).read_to_end(&mut data)?;
        } else {
            fs::File::open(directory.join(file))?
                .take(limit)
                .read_to_end(&mut data)?;
        }
        total += data.len() as u64;
        if total > LIMIT {
            return Err("patch input exceeds byte limit".into());
        }
        sources.push(data);
    }
    Ok(sources)
}

fn apply(directory: &Path, args: &Apply, out: &mut impl Write) -> Result<()> {
    let report = args.stat || args.numstat;
    let repo = if report && !args.check {
        None
    } else {
        Some(Repository::discover_scripting(directory)?)
    };
    if let Some(repo) = &repo
        && !args.check
        && repo.recover_apply()?
    {
        return Ok(());
    }
    let mut patches = Vec::new();
    let inputs = sources(directory, &args.files)?;
    for input in inputs {
        patches.extend(patch_exchange::parse(&input, args.strip, args.reverse)?);
    }
    if let Some(repo) = &repo {
        if repo.work_dir().is_some() {
            let root = worktree_prefix(repo, directory)?;
            if !root.is_empty() {
                let contains = |path: &[u8]| {
                    path.strip_prefix(root.as_slice())
                        .is_some_and(|rest| rest.starts_with(b"/"))
                };
                patches.retain(|patch| {
                    patch
                        .old
                        .as_deref()
                        .or(patch.new.as_deref())
                        .is_some_and(contains)
                });
                if patches
                    .iter()
                    .any(|patch| patch.new.as_deref().is_some_and(|path| !contains(path)))
                {
                    return Err("patch destination leaves the current directory".into());
                }
            }
        }
        let target = if args.cached {
            ApplyTarget::Index
        } else if args.index {
            ApplyTarget::Both
        } else {
            ApplyTarget::Worktree
        };
        repo.apply_patches(&patches, target, args.check)?;
    }
    if args.numstat {
        for patch in &patches {
            let stat = patch.stat();
            let display = stat.new.or(stat.old).unwrap_or_default();
            if stat.binary {
                out.write_all(b"-\t-\t")?;
            } else {
                write!(out, "{}\t{}\t", stat.added, stat.removed)?;
            }
            write_entry_path(out, display, false, false)?;
        }
    }
    if args.stat {
        let changes = CommitDiff {
            patch: Vec::new(),
            stats: patches
                .iter()
                .map(|patch| {
                    let stat = patch.stat();
                    rgit_core::log_show::FileStat {
                        path: display_path(patch),
                        insertions: stat.added,
                        deletions: stat.removed,
                        binary_sizes: None,
                    }
                })
                .collect(),
        };
        pretty::diff(out, &changes)?;
    }
    Ok(())
}

fn display_path(patch: &FilePatch) -> Vec<u8> {
    let stat = patch.stat();
    stat.new.or(stat.old).unwrap_or_default().to_vec()
}

fn format_patch(directory: &Path, args: &FormatPatch, out: &mut impl Write) -> Result<()> {
    let repo = Repository::discover_scripting(directory)?;
    let revision = args.revision.as_deref().map(os_bytes).transpose()?;
    let patches = repo.format_patches(revision, args.count)?;
    if patches.is_empty() {
        return Ok(());
    }
    let len = patches.len();
    let mut series = Vec::new();
    for (i, patch) in patches.into_iter().enumerate() {
        series.push(render(patch, i + 1, len)?);
    }
    if args.stdout {
        for (_, message) in series {
            out.write_all(&message)?;
        }
    } else {
        let target = args
            .output
            .as_ref()
            .map_or_else(|| directory.to_path_buf(), |path| directory.join(path));
        fs::create_dir_all(&target)?;
        for (name, bytes) in series {
            publish_interchange_file(&target.join(&name), &bytes)?;
            if let Some(dir) = args.output.as_ref() {
                out.write_all(os_bytes(dir.as_os_str())?)?;
                out.write_all(b"/")?;
            }
            writeln!(out, "{name}")?;
        }
    }
    Ok(())
}

fn render(patch: MailPatch, number: usize, total: usize) -> Result<(String, Vec<u8>)> {
    let commit = Commit::parse(&patch.commit, patch.id.kind())?;
    let subject = pretty::subject(commit.message);
    let mut slug = subject
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || b == b'.' {
                char::from(b)
            } else {
                '-'
            }
        })
        .take(72)
        .collect::<String>();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let name = format!(
        "{number:04}-{}.patch",
        if slug.is_empty() { "patch" } else { slug }
    );
    let mut bytes = Vec::new();
    writeln!(bytes, "From {} Mon Sep 17 00:00:00 2001", patch.id)?;
    bytes.write_all(b"From: ")?;
    bytes.write_all(&patch_exchange::mail_header(commit.author.name)?)?;
    bytes.write_all(b" <")?;
    if commit
        .author
        .email
        .iter()
        .any(|&b| matches!(b, 0 | b'\r' | b'\n' | b'<' | b'>'))
    {
        return Err("invalid patch author email".into());
    }
    bytes.write_all(commit.author.email)?;
    bytes.write_all(b">\n")?;
    let date = pretty::date(&commit.author, false);
    let parts = date.split_ascii_whitespace().collect::<Vec<_>>();
    let [weekday, month, day, clock, year, zone] = parts.as_slice() else {
        return Err("invalid patch author date".into());
    };
    writeln!(
        bytes,
        "Date: {weekday}, {day} {month} {year} {clock} {zone}"
    )?;
    bytes.write_all(b"Subject: ")?;
    let prefix = if total == 1 {
        "[PATCH] ".to_owned()
    } else {
        format!("[PATCH {number}/{total}] ")
    };
    bytes.write_all(&patch_exchange::mail_header(
        &[prefix.as_bytes(), &subject].concat(),
    )?)?;
    bytes.write_all(b"\nMIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n\n")?;
    let message = commit.message.trim_ascii_start();
    let mut lines = message.split_inclusive(|&b| b == b'\n');
    for line in lines.by_ref() {
        if line.trim_ascii().is_empty() {
            break;
        }
    }
    for line in lines {
        if line
            .iter()
            .position(|&b| b != b'>')
            .is_some_and(|i| line[i..].starts_with(b"From "))
        {
            bytes.push(b'>');
        }
        bytes.extend_from_slice(line);
    }
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes.write_all(b"---\n")?;
    pretty::diff(
        &mut bytes,
        &CommitDiff {
            patch: Vec::new(),
            stats: patch.stats,
        },
    )?;
    bytes.push(b'\n');
    bytes.extend_from_slice(&patch.patch);
    bytes.push(b'\n');
    Ok((name, bytes))
}

fn am(directory: &Path, args: &Am, overrides: &[OsString]) -> Result<()> {
    let repo = Repository::discover_scripting(directory)?;
    let settings = crate::external_git::settings(directory, Some(&repo), overrides)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let committer = crate::identity_with_stack(&repo, "COMMITTER", now, &settings)?;
    let mut input = Vec::new();
    let action = if args.resume {
        AmAction::Continue
    } else if args.skip {
        AmAction::Skip
    } else if args.abort {
        AmAction::Abort
    } else {
        for source in sources(directory, &args.files)? {
            input.extend_from_slice(&source);
            if !input.ends_with(b"\n") {
                input.push(b'\n');
            }
        }
        AmAction::Start(&input)
    };
    use rgit_core::write::{Hook, HookRunner};
    let hooks = if args.no_verify || args.abort {
        None
    } else {
        Some(crate::external_git::Hooks::new(
            &repo,
            directory,
            overrides,
            &[Hook::ApplypatchMsg, Hook::PreApplypatch],
        )?)
    };
    repo.am_with_hooks(
        action,
        &committer,
        hooks.as_ref().map(|runner| runner as &dyn HookRunner),
    )?;
    Ok(())
}
