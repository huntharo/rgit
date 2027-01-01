use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    BStr, Repository,
    log_show::{Commit, CommitDiff},
    patch_exchange::{self, FilePatch, MailPatch},
    write::{AmAction, ApplyTarget, PatchMode, ThreeWayApply, publish_interchange_file},
};

use crate::{Command, Result, os_bytes, pretty, worktree_prefix, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum PatchCommand {
    Apply(Box<Apply>),
    FormatPatch(Box<FormatPatch>),
    Am(Box<Am>),
    /// Split mbox files into numbered messages.
    Mailsplit(Box<MailSplit>),
    /// Extract a commit log and patch from single-part mail.
    Mailinfo(Box<MailInfo>),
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
        &mut crate::runner::stdin(),
        out,
    )?;
    Ok(())
}

#[derive(Args)]
pub struct Apply {
    #[arg(long)]
    summary: bool,
    // Split the generated argument builders, keeping flag order intact.
    #[command(flatten)]
    input: Box<ApplyInput>,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(short = 'N', long)]
    intent_to_add: bool,
    #[arg(long)]
    reject: bool,
    #[command(flatten)]
    matching: Box<ApplyMatching>,
    #[arg(long)]
    check: bool,
    #[arg(long)]
    stat: bool,
    #[arg(long)]
    numstat: bool,
    #[command(flatten)]
    target: Box<ApplyTargetArgs>,
}

#[derive(Args)]
#[group(skip)]
struct ApplyInput {
    /// Permit hunks without surrounding context.
    #[arg(long)]
    unidiff_zero: bool,
    /// Write the patch's preimage index instead of applying the diff.
    #[arg(long, value_name = "FILE")]
    build_fake_ancestor: Option<PathBuf>,
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    allow_empty: bool,
    #[arg(long)]
    recount: bool,
    #[arg(long)]
    inaccurate_eof: bool,
    #[arg(long, alias = "allow-binary-replacement")]
    binary: bool,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[command(flatten)]
    verbose: crate::shared_args::VerboseArg,
}

#[derive(Args)]
#[group(skip)]
struct ApplyMatching {
    #[command(flatten)]
    filters: apply::Filters,
    #[arg(long = "directory")]
    patch_directory: Option<OsString>,
    #[arg(long)]
    whitespace: Option<String>,
    #[arg(
        long,
        alias = "ignore-space-change",
        overrides_with = "no_ignore_whitespace"
    )]
    ignore_whitespace: bool,
    #[arg(
        long,
        alias = "no-ignore-space-change",
        overrides_with = "ignore_whitespace"
    )]
    no_ignore_whitespace: bool,
}

#[derive(Args)]
#[group(skip)]
struct ApplyTargetArgs {
    #[arg(long, conflicts_with = "cached")]
    index: bool,
    #[arg(long)]
    cached: bool,
    #[arg(short = 'R', long)]
    reverse: bool,
    /// Merge with the preimage blobs named on `index` lines; implies
    /// `--index` unless `--cached` is given.
    #[arg(short = '3', long = "3way", overrides_with = "no_three_way")]
    three_way: bool,
    #[arg(long = "no-3way", overrides_with = "three_way")]
    no_three_way: bool,
    #[arg(short = 'p', default_value_t = 1)]
    strip: usize,
    files: Vec<PathBuf>,
}

/// `-<n>` and the legacy `-n <n>` reach clap as `--max-count=<n>`; see
/// `normalize_format_patch` in `main.rs`.
// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
pub struct FormatPatch {
    #[command(flatten)]
    output: FormatPatchOutput,
    #[command(flatten)]
    headers: FormatPatchHeaders,
    #[command(flatten)]
    body: FormatPatchBody,
    #[command(flatten)]
    extra: Box<FormatPatchExtra>,
}

#[derive(Args)]
#[group(skip)]
struct FormatPatchExtra {
    #[arg(long, overrides_with = "no_stat")]
    stat: bool,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..))]
    start_number: u64,
    #[arg(short = 'k', long, overrides_with = "no_keep_subject")]
    keep_subject: bool,
    #[arg(long, overrides_with = "keep_subject")]
    no_keep_subject: bool,
    #[arg(long)]
    numbered_files: bool,
    #[arg(long)]
    binary: bool,
    #[arg(long)]
    full_index: bool,
    #[command(flatten)]
    abbrev: crate::shared_args::AbbrevArgs,
    #[arg(long, overrides_with = "find_renames")]
    no_renames: bool,
    #[arg(short = 'M', long, num_args = 0..=1, require_equals = true, default_missing_value = "50%", overrides_with = "no_renames")]
    find_renames: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct FormatPatchOutput {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(short = 'o', long = "output-directory", conflicts_with = "stdout")]
    output: Option<PathBuf>,
    #[arg(long)]
    stdout: bool,
    #[arg(long = "max-count", value_name = "count")]
    count: Option<usize>,
    #[arg(short = 'n', long, overrides_with = "no_numbered")]
    numbered: bool,
    #[arg(short = 'N', long, overrides_with = "numbered")]
    no_numbered: bool,
    #[arg(long, overrides_with = "no_cover_letter")]
    cover_letter: bool,
    #[arg(long, overrides_with = "cover_letter")]
    no_cover_letter: bool,
}

#[derive(Args)]
#[group(skip)]
struct FormatPatchHeaders {
    #[arg(short = 'v', long = "reroll-count", value_name = "n")]
    reroll_count: Option<String>,
    #[arg(long, value_name = "prefix")]
    subject_prefix: Option<String>,
    #[arg(long)]
    rfc: bool,
    #[arg(long, value_name = "message-id")]
    in_reply_to: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "shallow", require_equals = true, overrides_with = "no_thread")]
    thread: Option<String>,
    #[arg(long, overrides_with = "thread")]
    no_thread: bool,
    #[arg(short = 's', long, overrides_with = "no_signoff")]
    signoff: bool,
    #[arg(long, overrides_with = "signoff")]
    no_signoff: bool,
}

#[derive(Args)]
#[group(skip)]
struct FormatPatchBody {
    #[arg(long, value_name = "commit", overrides_with_all = ["no_base", "base"])]
    base: Option<OsString>,
    #[arg(long, overrides_with = "base")]
    no_base: bool,
    #[arg(long)]
    zero_commit: bool,
    #[arg(long, overrides_with = "stat")]
    no_stat: bool,
    #[arg(long, value_name = "signature", overrides_with = "no_signature")]
    signature: Option<String>,
    #[arg(long, overrides_with = "signature")]
    no_signature: bool,
    revision: Option<OsString>,
}

#[derive(Args)]
pub struct MailSplit {
    #[arg(short = 'o')]
    output: PathBuf,
    #[arg(long)]
    keep_cr: bool,
    #[arg(short = 'b')]
    bare: bool,
    files: Vec<PathBuf>,
}

#[derive(Args)]
pub struct MailInfo {
    #[arg(long)]
    scissors: bool,
    message: PathBuf,
    patch: PathBuf,
}

#[derive(Args)]
pub struct Am {
    #[command(flatten)]
    action: AmActionArgs,
    #[command(flatten)]
    patch: AmPatchArgs,
    #[command(flatten)]
    message: AmMessageArgs,
    #[command(flatten)]
    extra: Box<AmExtraArgs>,
}

#[derive(Args)]
#[group(skip)]
struct AmActionArgs {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[arg(long, value_name = "fix|strip|error|error-all|warn|nowarn")]
    whitespace: Option<String>,
    #[arg(short = 'n', long, overrides_with = "verify")]
    no_verify: bool,
    #[arg(long, overrides_with = "no_verify")]
    verify: bool,
    #[arg(long = "continue", conflicts_with_all = ["skip", "abort", "quit", "files"])]
    resume: bool,
    #[arg(long, conflicts_with_all = ["abort", "quit", "files"])]
    skip: bool,
    #[arg(long, conflicts_with_all = ["quit", "files"])]
    abort: bool,
    #[arg(long, conflicts_with = "files")]
    quit: bool,
    /// Record a stopped empty patch as an empty commit.
    #[arg(long, conflicts_with_all = ["skip", "abort", "quit", "files"])]
    allow_empty: bool,
}

#[derive(Args)]
#[group(skip)]
struct AmExtraArgs {
    #[arg(long, overrides_with = "signoff")]
    no_signoff: bool,
    #[arg(short = 'k', long, overrides_with = "no_keep")]
    keep: bool,
    #[arg(long, overrides_with = "keep")]
    no_keep: bool,
    #[arg(long)]
    committer_date_is_author_date: bool,
    #[arg(long)]
    ignore_date: bool,
    #[arg(long, value_name = "FORMAT", value_parser = ["mbox", "mboxrd"])]
    patch_format: Option<String>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "raw", value_parser = ["raw", "diff"])]
    show_current_patch: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct AmPatchArgs {
    #[arg(short = '3', long = "3way", overrides_with = "no_three_way")]
    three_way: bool,
    #[arg(long = "no-3way", overrides_with = "three_way")]
    no_three_way: bool,
    #[arg(long, overrides_with = "no_keep_cr")]
    keep_cr: bool,
    #[arg(long, overrides_with = "keep_cr")]
    no_keep_cr: bool,
    #[arg(short = 'c', long, overrides_with = "no_scissors")]
    scissors: bool,
    #[arg(long, overrides_with = "scissors")]
    no_scissors: bool,
}

#[derive(Args)]
#[group(skip)]
struct AmMessageArgs {
    #[arg(short = 's', long, overrides_with = "no_signoff")]
    signoff: bool,
    #[arg(short = 'm', long, overrides_with = "no_message_id")]
    message_id: bool,
    #[arg(long, overrides_with = "message_id")]
    no_message_id: bool,
    #[arg(long, value_name = "drop|keep|stop")]
    empty: Option<String>,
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
        PatchCommand::Apply(args) => {
            return apply::run_apply(directory, args, overrides, out).map(Some);
        }
        PatchCommand::FormatPatch(args) => format_patch(directory, args, overrides, out)?,
        PatchCommand::Am(args) => am(directory, args, overrides, out)?,
        PatchCommand::Mailsplit(args) => {
            let mut messages = Vec::new();
            for source in sources(directory, &args.files)? {
                messages.extend(patch_exchange::split_mailbox(
                    &source,
                    args.keep_cr,
                    args.bare,
                )?);
            }
            let output = directory.join(&args.output);
            for (index, bytes) in messages.iter().enumerate() {
                rgit_core::write::create_interchange_file(
                    &output.join(format!("{:04}", index + 1)),
                    bytes,
                )?;
            }
            writeln!(out, "{}", messages.len())?;
        }
        PatchCommand::Mailinfo(args) => {
            let info = patch_exchange::mail_info(&sources(directory, &[])?[0], args.scissors)?;
            for (path, data) in [(&args.message, &info.body), (&args.patch, &info.patch)] {
                if path.as_os_str() != "/dev/null" {
                    publish_interchange_file(&directory.join(path), data)?;
                }
            }
            for (key, value) in [
                ("Author", info.author.name),
                ("Email", info.author.email),
                ("Subject", info.subject),
                ("Date", info.date),
            ] {
                if key == "Date" && value.is_empty() {
                    continue;
                }
                write!(out, "{key}: ")?;
                out.write_all(&value)?;
                writeln!(out)?;
            }
            writeln!(out)?;
        }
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
            crate::runner::stdin().take(limit).read_to_end(&mut data)?;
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

mod apply;

fn display_path(patch: &FilePatch) -> Vec<u8> {
    let stat = patch.stat();
    stat.new.or(stat.old).unwrap_or_default().to_vec()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Thread {
    None,
    Shallow,
    Deep,
}

/// Everything a series needs beyond each commit: numbering, threading and
/// the extra lines `--signoff` and `--base` add.
struct Series {
    first: usize,
    last: usize,
    renames: Option<Option<u8>>,
    prefix: String,
    numbered: bool,
    thread: Thread,
    in_reply_to: Option<String>,
    stamp: u64,
    email: Vec<u8>,
    signoff: Option<Vec<u8>>,
    base: Option<Vec<u8>>,
    zero_commit: bool,
    stat: bool,
    version: Option<String>,
    signature: Option<Vec<u8>>,
    cover: bool,
    keep_subject: bool,
    numbered_files: bool,
    full_index: bool,
}

fn message_id(value: &str) -> String {
    let value = value.trim();
    if value.starts_with('<') {
        value.to_owned()
    } else {
        format!("<{value}>")
    }
}

/// Git's Boolean config spellings; `None` for anything else.
fn config_boolean(value: &[u8]) -> Option<bool> {
    match value.to_ascii_lowercase().as_slice() {
        b"true" | b"yes" | b"on" => Some(true),
        b"" | b"false" | b"no" | b"off" => Some(false),
        digits => std::str::from_utf8(digits)
            .ok()
            .and_then(|digits| digits.parse::<i64>().ok())
            .map(|number| number != 0),
    }
}

/// The `--base=auto` base: the merge base of the current branch's upstream
/// and the series tip, which must precede every patch.
fn auto_base(
    repo: &Repository,
    patches: &[MailPatch],
    first_parent: Option<rgit_core::ObjectId>,
) -> Result<(rgit_core::ObjectId, Vec<rgit_core::ObjectId>)> {
    const NO_UPSTREAM: &str = "failed to get upstream, if you want to record base commit automatically,\nplease use git branch --set-upstream-to to track a remote branch.\nOr you could specify base commit by --base=<base-commit-id> manually";
    if repo.current_branch()?.is_none() {
        return Err(NO_UPSTREAM.into());
    }
    let upstream = repo
        .resolve(BStr::new(b"@{upstream}"))
        .map_err(|_| NO_UPSTREAM)?
        .to_string();
    let (Some(first), Some(tip)) = (patches.first(), patches.last()) else {
        return Err(NO_UPSTREAM.into());
    };
    let tip = tip.id.to_string();
    let bases = repo.merge_bases(
        BStr::new(upstream.as_bytes()),
        BStr::new(tip.as_bytes()),
        rgit_core::GraphLimits::default(),
    )?;
    let [base] = bases.as_slice() else {
        return Err("could not find exact merge base".into());
    };
    let base = *base;
    let (hex, first_hex) = (base.to_string(), first.id.to_string());
    if !repo.is_ancestor(
        BStr::new(hex.as_bytes()),
        BStr::new(first_hex.as_bytes()),
        rgit_core::GraphLimits::default(),
    )? {
        return Err("base commit should be the ancestor of revision list".into());
    }
    if patches.iter().any(|patch| patch.id == base) {
        return Err("base commit shouldn't be in revision list".into());
    }
    let hex = base.to_string();
    Ok(repo.series_base(BStr::new(hex.as_bytes()), first_parent)?)
}

fn format_patch(
    directory: &Path,
    args: &FormatPatch,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<()> {
    let repo = Repository::discover_scripting(directory)?;
    let settings = crate::external_git::settings(directory, Some(&repo), overrides)?;
    let config = |name: &[u8]| -> Option<Vec<u8>> {
        crate::external_git::setting(&settings, b"format", None, name).map(|setting| {
            setting
                .entry
                .value
                .clone()
                .unwrap_or_else(|| b"true".to_vec())
        })
    };
    let truthy = |value: &[u8]| {
        !matches!(
            value.to_ascii_lowercase().as_slice(),
            b"false" | b"no" | b"off" | b"0" | b""
        )
    };
    let revision = args.body.revision.as_deref().map(os_bytes).transpose()?;
    let renames = if args.extra.no_renames {
        Some(None)
    } else {
        args.extra
            .find_renames
            .as_deref()
            .map(crate::rename_threshold)
            .transpose()?
            .map(Some)
    };
    let patches = repo.format_patches_with_renames(
        revision.map(BStr::new),
        args.output.count,
        Some(&settings),
        renames,
    )?;
    if patches.is_empty() {
        return Ok(());
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let thread = if args.headers.no_thread {
        Thread::None
    } else {
        match args
            .headers
            .thread
            .as_deref()
            .map(str::as_bytes)
            .map(<[u8]>::to_vec)
            .or_else(|| config(b"thread"))
        {
            None => Thread::None,
            Some(value) => match value.to_ascii_lowercase().as_slice() {
                b"deep" => Thread::Deep,
                b"shallow" | b"" => Thread::Shallow,
                other if truthy(other) => Thread::Shallow,
                _ => Thread::None,
            },
        }
    };
    let cover = args.output.cover_letter
        || !args.output.no_cover_letter
            && config(b"coverletter").is_some_and(|value| truthy(&value));
    let total = patches.len();
    let first = usize::try_from(args.extra.start_number)?;
    let last = first
        .checked_add(total - 1)
        .ok_or("patch series numbering overflow")?;
    let numbered = if args.output.no_numbered {
        false
    } else if args.output.numbered {
        true
    } else {
        match config(b"numbered").map(|value| value.to_ascii_lowercase()) {
            Some(value) if value == b"auto" => total > 1 || cover,
            Some(value) => truthy(&value),
            None => total > 1 || cover,
        }
    };
    let mut prefix = match &args.headers.subject_prefix {
        Some(prefix) => prefix.clone(),
        None => match config(b"subjectprefix") {
            Some(prefix) => String::from_utf8(prefix)?,
            None => "PATCH".to_owned(),
        },
    };
    if args.headers.rfc {
        prefix = format!("RFC {prefix}");
    }
    let version = args.headers.reroll_count.clone();
    if let Some(version) = &version {
        if version.is_empty()
            || version.contains('/')
            || version.contains('\\')
            || version.contains("..")
            || version
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == 0x7f)
        {
            return Err(format!("invalid reroll count '{version}'").into());
        }
        prefix = if prefix.is_empty() {
            format!("v{version}")
        } else {
            format!("{prefix} v{version}")
        };
    }
    let signoff = args.headers.signoff
        || !args.headers.no_signoff && config(b"signoff").is_some_and(|value| truthy(&value));
    // Plain patch mail gets its sender and date from the recorded author.
    let committer = if cover || signoff || thread != Thread::None {
        Some(crate::identity_with_stack(
            &repo,
            "COMMITTER",
            now.as_secs().try_into()?,
            &settings,
        )?)
    } else {
        None
    };
    let signoff = committer.as_ref().filter(|_| signoff).map(|committer| {
        let mut line = b"Signed-off-by: ".to_vec();
        line.extend_from_slice(&committer.name);
        line.extend_from_slice(b" <");
        line.extend_from_slice(&committer.email);
        line.push(b'>');
        line
    });
    let first_commit = Commit::parse(&patches[0].commit, patches[0].id.kind())?;
    let first_parent = first_commit.parents.first().copied();
    // `--base=auto` and `format.useAutoBase` infer the base from the
    // upstream of the current branch; `whenAble` drops the trailers instead
    // of failing when no base can be inferred.
    let explicit = match (&args.body.base, args.body.no_base) {
        (Some(base), false) => Some(os_bytes(base)?),
        _ => None,
    };
    // The setting is validated even when the command line overrides it.
    let configured = match config(b"useautobase") {
        None => None,
        Some(value) if value.eq_ignore_ascii_case(b"whenable") => Some(false),
        Some(value) => match config_boolean(&value) {
            Some(true) => Some(true),
            Some(false) => None,
            None => {
                return Err(format!(
                    "bad boolean config value '{}' for 'format.useautobase'",
                    String::from_utf8_lossy(&value)
                )
                .into());
            }
        },
    };
    let auto = match explicit {
        Some(base) if base == b"auto" => Some(true),
        Some(_) => None,
        None if args.body.no_base => None,
        None => configured,
    };
    let base = match (explicit, auto) {
        (_, Some(strict)) => match auto_base(&repo, &patches, first_parent) {
            Ok(found) => Some(found),
            Err(_) if !strict => None,
            Err(error) => return Err(error),
        },
        (Some(base), None) => Some(repo.series_base(BStr::new(base), first_parent)?),
        (None, None) => None,
    };
    let base = base.map(|(base, prerequisites)| {
        let mut text = format!("base-commit: {base}\n").into_bytes();
        for id in prerequisites {
            text.extend_from_slice(format!("prerequisite-patch-id: {id}\n").as_bytes());
        }
        text
    });
    let series = Series {
        first,
        last,
        renames,
        prefix,
        numbered,
        thread,
        in_reply_to: args.headers.in_reply_to.as_deref().map(message_id),
        stamp: now.as_secs(),
        email: committer
            .as_ref()
            .map(|who| who.email.clone())
            .unwrap_or_default(),
        signoff,
        base,
        zero_commit: args.body.zero_commit,
        stat: args.extra.stat || !args.body.no_stat,
        version,
        cover,
        keep_subject: args.extra.keep_subject && !args.extra.no_keep_subject,
        numbered_files: args.extra.numbered_files,
        full_index: args.extra.full_index || args.extra.abbrev.no_abbrev,
        signature: if args.body.no_signature {
            None
        } else {
            match &args.body.signature {
                Some(text) => Some(text.clone().into_bytes()),
                None => match config(b"signature") {
                    Some(text) => Some(text),
                    None => Some(format!("rgit {}", env!("CARGO_PKG_VERSION")).into_bytes()),
                },
            }
            .filter(|text| !text.is_empty())
        },
    };
    let hex_len = repo.object_hash().byte_len() * 2;
    let abbrev_len = match args.extra.abbrev.requested(hex_len)? {
        Some(None) => Some(hex_len),
        Some(Some(0)) | None => None,
        Some(Some(n)) => Some(n),
    };
    let mut abbreviations = repo.abbreviations(abbrev_len)?;
    let mut ids = Vec::new();
    let needs_ids = series.thread != Thread::None;
    if args.output.stdout {
        // Stream directly into a buffered writer so `--stdout` avoids
        // buffering every rendered patch message in memory.
        let mut buffered = std::io::BufWriter::with_capacity(64 * 1024, out);
        if let Some(committer) = committer.as_ref().filter(|_| cover) {
            let tip = patches[total - 1].id;
            let id = if needs_ids {
                format!(
                    "<cover.{}.git.{}>",
                    series.stamp,
                    String::from_utf8_lossy(&series.email)
                )
            } else {
                String::new()
            };
            let headers = series.thread_headers(&ids, &id);
            let body = cover_letter(
                &repo,
                &series,
                &patches,
                (first_parent, tip),
                &settings,
                committer,
                headers,
            )?;
            if needs_ids {
                ids.push(id);
            }
            buffered.write_all(&body)?;
        }
        for (index, patch) in patches.into_iter().enumerate() {
            let number = first + index;
            let id = if needs_ids {
                format!(
                    "<{}.{}.git.{}>",
                    patch.id,
                    series.stamp,
                    String::from_utf8_lossy(&series.email)
                )
            } else {
                String::new()
            };
            let headers = series.thread_headers(&ids, &id);
            let attach_base = index == 0 && !cover;
            let (_, bytes) = render(
                patch,
                number,
                last,
                &series,
                headers,
                attach_base,
                &mut abbreviations,
            )?;
            if needs_ids {
                ids.push(id);
            }
            // Git separates consecutive patch mails, but not the cover letter
            // from the first patch, with an empty line.
            if index > 0 {
                buffered.write_all(b"\n")?;
            }
            buffered.write_all(&bytes)?;
        }
        buffered.flush()?;
    } else {
        let mut messages = Vec::with_capacity(patches.len() + usize::from(cover));
        if let Some(committer) = committer.as_ref().filter(|_| cover) {
            let tip = patches[total - 1].id;
            let id = if needs_ids {
                format!(
                    "<cover.{}.git.{}>",
                    series.stamp,
                    String::from_utf8_lossy(&series.email)
                )
            } else {
                String::new()
            };
            let headers = series.thread_headers(&ids, &id);
            let body = cover_letter(
                &repo,
                &series,
                &patches,
                (first_parent, tip),
                &settings,
                committer,
                headers,
            )?;
            if needs_ids {
                ids.push(id);
            }
            messages.push((series.file_name(first - 1, "cover-letter"), body));
        }
        for (index, patch) in patches.into_iter().enumerate() {
            let number = first + index;
            let id = if needs_ids {
                format!(
                    "<{}.{}.git.{}>",
                    patch.id,
                    series.stamp,
                    String::from_utf8_lossy(&series.email)
                )
            } else {
                String::new()
            };
            let headers = series.thread_headers(&ids, &id);
            let attach_base = index == 0 && !cover;
            let (name, bytes) = render(
                patch,
                number,
                last,
                &series,
                headers,
                attach_base,
                &mut abbreviations,
            )?;
            if needs_ids {
                ids.push(id);
            }
            messages.push((name, bytes));
        }
        let target = args
            .output
            .output
            .as_ref()
            .map_or_else(|| directory.to_path_buf(), |path| directory.join(path));
        fs::create_dir_all(&target)?;
        for (name, bytes) in messages {
            publish_interchange_file(&target.join(&name), &bytes)?;
            if !args.output.quiet.is_quiet() {
                if let Some(dir) = args.output.output.as_ref() {
                    let raw = os_bytes(dir.as_os_str())?;
                    out.write_all(raw)?;
                    out.write_all(output_dir_separator(raw, cfg!(windows)))?;
                }
                writeln!(out, "{name}")?;
            }
        }
    }
    Ok(())
}

/// A file-name slug: ASCII letters, digits and `_` stay; runs of `.`
/// become one `.`; any other run becomes one `-`. Leading and trailing `-`
/// and `.` are dropped.
fn sanitized_subject(subject: &[u8]) -> String {
    let mut slug = String::new();
    for &byte in subject {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            slug.push(char::from(byte));
        } else if byte == b'.' {
            if !slug.ends_with('.') {
                slug.push('.');
            }
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches(|c| c == '-' || c == '.').to_owned()
}

/// Git's default patch `index` lines use unique abbreviations, except for
/// `GIT binary patch` sections where Git retains full object IDs.
pub(crate) fn abbreviate_index(
    patch: &[u8],
    abbreviations: &mut rgit_core::log_show::Abbreviations,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(patch.len());
    let mut cursor = 0usize;
    while cursor < patch.len() {
        let index_start = if cursor == 0 && patch.starts_with(b"index ") {
            Some(0)
        } else {
            patch[cursor..]
                .windows(7)
                .position(|window| window == b"\nindex ")
                .map(|off| cursor + off + 1)
        };
        let Some(pos) = index_start else {
            out.extend_from_slice(&patch[cursor..]);
            break;
        };
        out.extend_from_slice(&patch[cursor..pos]);
        let line_end = patch[pos..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(patch.len(), |off| pos + off + 1);
        let line = &patch[pos..line_end];
        let next_is_binary = patch[line_end..].starts_with(b"GIT binary patch");
        let rest = &line[b"index ".len()..];
        let end = rest
            .iter()
            .position(|&byte| byte == b' ' || byte == b'\n')
            .unwrap_or(rest.len());
        if !next_is_binary
            && let Some((old, new)) = std::str::from_utf8(&rest[..end])
                .ok()
                .and_then(|pair| pair.split_once(".."))
            && let (Ok(old_id), Ok(new_id)) = (
                rgit_core::ObjectId::from_hex(old.as_bytes()),
                rgit_core::ObjectId::from_hex(new.as_bytes()),
            )
        {
            out.extend_from_slice(b"index ");
            out.extend_from_slice(abbreviations.diff_id(old_id)?.as_bytes());
            out.extend_from_slice(b"..");
            out.extend_from_slice(abbreviations.diff_id(new_id)?.as_bytes());
            out.extend_from_slice(&rest[end..]);
        } else {
            out.extend_from_slice(line);
        }
        cursor = line_end;
    }
    Ok(out)
}

impl Series {
    fn sign(&self, bytes: &mut Vec<u8>) {
        if let Some(signature) = &self.signature {
            bytes.extend_from_slice(b"-- \n");
            bytes.extend_from_slice(signature);
            bytes.extend_from_slice(b"\n\n");
        }
    }

    fn subject_prefix(&self, number: usize, total: usize) -> String {
        if self.keep_subject {
            return String::new();
        }
        let mut inner = self.prefix.clone();
        if self.numbered {
            if !inner.is_empty() {
                inner.push(' ');
            }
            let width = total.to_string().len();
            inner.push_str(&format!("{number:0width$}/{total}"));
        }
        if inner.is_empty() {
            String::new()
        } else {
            format!("[{inner}] ")
        }
    }

    /// Git keeps whole file names under 64 bytes.
    fn file_name(&self, number: usize, slug: &str) -> String {
        if self.numbered_files {
            return number.to_string();
        }
        let mut name = match &self.version {
            Some(version) => format!("v{version}-{number:04}-{slug}"),
            None => format!("{number:04}-{slug}"),
        };
        let max_stem = 64 - ".patch".len() - 1;
        if name.len() > max_stem {
            let cut = name.floor_char_boundary(max_stem);
            name.truncate(cut);
        }
        name.push_str(".patch");
        name
    }

    /// `Message-ID`, `In-Reply-To` and `References` for the next message,
    /// given the IDs already emitted.
    fn thread_headers(&self, previous: &[String], id: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut references: Vec<&str> = self.in_reply_to.iter().map(String::as_str).collect();
        let reply = match self.thread {
            Thread::None => self.in_reply_to.as_deref(),
            Thread::Shallow => {
                // The thread root is the cover letter, else the message being
                // replied to, else the first patch.
                let root = if self.cover {
                    previous.first().map(String::as_str)
                } else {
                    None
                };
                match root {
                    Some(root) => {
                        references.push(root);
                        Some(root)
                    }
                    None if self.in_reply_to.is_some() => self.in_reply_to.as_deref(),
                    None => {
                        references.extend(previous.first().map(String::as_str));
                        previous.first().map(String::as_str)
                    }
                }
            }
            Thread::Deep => {
                references.extend(previous.iter().map(String::as_str));
                previous
                    .last()
                    .map(String::as_str)
                    .or(self.in_reply_to.as_deref())
            }
        };
        if self.thread != Thread::None {
            out.extend_from_slice(format!("Message-ID: {id}\n").as_bytes());
        }
        if let Some(reply) = reply {
            out.extend_from_slice(format!("In-Reply-To: {reply}\nReferences: ").as_bytes());
            out.extend_from_slice(references.join("\n\t").as_bytes());
            out.push(b'\n');
        }
        out
    }
}

fn person_date(name: &[u8], email: &[u8], seconds: i64, offset_minutes: i32) -> Result<String> {
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let minutes = offset_minutes.unsigned_abs();
    let zone = format!("{sign}{:02}{:02}", minutes / 60, minutes % 60);
    let person = rgit_core::log_show::Person {
        raw: b"",
        name,
        email,
        seconds,
        zone: &zone,
    };
    mail_date(&pretty::date(&person, false))
}

fn mail_date(date: &str) -> Result<String> {
    let parts = date.split_ascii_whitespace().collect::<Vec<_>>();
    let [weekday, month, day, clock, year, zone] = parts.as_slice() else {
        return Err("invalid patch author date".into());
    };
    Ok(format!("{weekday}, {day} {month} {year} {clock} {zone}"))
}

fn sender(name: &[u8], email: &[u8]) -> Result<Vec<u8>> {
    if email
        .iter()
        .any(|&b| matches!(b, 0 | b'\r' | b'\n' | b'<' | b'>'))
    {
        return Err("invalid patch author email".into());
    }
    let mut bytes = b"From: ".to_vec();
    bytes.extend_from_slice(&patch_exchange::encode_header(
        name,
        patch_exchange::HeaderKind::Address,
        b"From: ".len(),
    )?);
    // Encoded words can already span several lines. Fold the mailbox
    // as one unit if it would take the final line beyond column 78.
    let column = bytes
        .rsplit(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default()
        .len();
    if column + email.len() + 3 > 78 {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(b" <");
    bytes.extend_from_slice(email);
    bytes.extend_from_slice(b">\n");
    Ok(bytes)
}

/// A `Subject:` header for `[prefix] subject`. The prefix stays plain.
/// Plain ASCII folds at spaces to keep lines within 78 columns, as Git
/// does; other text uses folded RFC 2047 encoded words.
fn subject_header(prefix: &[u8], subject: &[u8]) -> Result<Vec<u8>> {
    let mut out = b"Subject: ".to_vec();
    out.extend_from_slice(prefix);
    let encoded =
        patch_exchange::encode_header(subject, patch_exchange::HeaderKind::Subject, out.len())?;
    if encoded != subject {
        out.extend_from_slice(&encoded);
        return Ok(out);
    }
    let text = [prefix, subject].concat();
    let mut out = b"Subject:".to_vec();
    let mut column = out.len();
    for (index, word) in text.split(|&byte| byte == b' ').enumerate() {
        if index > 0 && column + 1 + word.len() > 78 {
            out.extend_from_slice(b"\n");
            column = 0;
        }
        out.push(b' ');
        out.extend_from_slice(word);
        column += 1 + word.len();
    }
    Ok(out)
}

/// One file header of a patch, collected for Git's `--summary` lines.
#[derive(Default)]
struct FileHeader {
    old_path: Option<Vec<u8>>,
    new_path: Option<Vec<u8>>,
    old_mode: Option<Vec<u8>>,
    new_mode: Option<Vec<u8>>,
    rename_from: Option<Vec<u8>>,
    rename_to: Option<Vec<u8>>,
    similarity: Option<Vec<u8>>,
}

impl FileHeader {
    fn finish(self, out: &mut Vec<u8>) {
        let renamed = if let (Some(from), Some(to)) = (&self.rename_from, &self.rename_to) {
            out.extend_from_slice(b" rename ");
            out.extend_from_slice(&rgit_core::rename_stat_path(from, to));
            out.extend_from_slice(b" (");
            out.extend_from_slice(self.similarity.as_deref().unwrap_or(b"100%"));
            out.extend_from_slice(b")\n");
            true
        } else {
            false
        };
        if let (Some(old), Some(new)) = (&self.old_mode, &self.new_mode) {
            out.extend_from_slice(b" mode change ");
            out.extend_from_slice(old);
            out.extend_from_slice(b" => ");
            out.extend_from_slice(new);
            if !renamed {
                out.push(b' ');
                out.extend_from_slice(self.new_path.as_deref().unwrap_or_default());
            }
            out.push(b'\n');
        }
    }
}

/// Git's `--summary` lines for creations, deletions, mode changes and renames.
fn summary(patch: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut header = FileHeader::default();
    let line_with = |out: &mut Vec<u8>, parts: &[&[u8]]| {
        out.push(b' ');
        for part in parts {
            out.extend_from_slice(part);
        }
        out.push(b'\n');
    };
    for line in patch.split(|&byte| byte == b'\n') {
        if let Some(rest) = line.strip_prefix(b"diff --git ") {
            std::mem::take(&mut header).finish(&mut out);
            let strip_side = |raw: &[u8], prefix: &[u8]| -> Option<Vec<u8>> {
                if let Some(inner) = raw.strip_prefix(b"\"").and_then(|s| s.strip_suffix(b"\"")) {
                    inner
                        .strip_prefix(prefix)
                        .map(|tail| [b"\"".as_slice(), tail, b"\""].concat())
                } else {
                    raw.strip_prefix(prefix).map(<[u8]>::to_vec)
                }
            };
            // Quoted or unquoted `a/<path> b/<path>` with equal halves for non-renames.
            let half = rest.len().saturating_sub(1) / 2;
            if rest.len() % 2 == 1 && rest.get(half) == Some(&b' ') {
                header.old_path = strip_side(&rest[..half], b"a/");
                header.new_path = strip_side(&rest[half + 1..], b"b/");
            }
        } else if let Some(mode) = line.strip_prefix(b"new file mode ") {
            let path = header.new_path.clone().unwrap_or_default();
            line_with(&mut out, &[b"create mode ", mode, b" ", &path]);
        } else if let Some(mode) = line.strip_prefix(b"deleted file mode ") {
            let path = header.old_path.clone().unwrap_or_default();
            line_with(&mut out, &[b"delete mode ", mode, b" ", &path]);
        } else if let Some(mode) = line.strip_prefix(b"old mode ") {
            header.old_mode = Some(mode.to_vec());
        } else if let Some(mode) = line.strip_prefix(b"new mode ") {
            header.new_mode = Some(mode.to_vec());
        } else if let Some(path) = line.strip_prefix(b"rename from ") {
            header.rename_from = Some(path.to_vec());
        } else if let Some(path) = line.strip_prefix(b"rename to ") {
            header.rename_to = Some(path.to_vec());
        } else if let Some(score) = line.strip_prefix(b"similarity index ") {
            header.similarity = Some(score.to_vec());
        }
    }
    header.finish(&mut out);
    out
}

fn diffstat(stats: Vec<rgit_core::log_show::FileStat>, patch: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pretty::diff_stat(
        &mut bytes,
        &CommitDiff {
            stats,
            ..Default::default()
        },
        false,
        pretty::StatLimits {
            width: Some(72),
            ..Default::default()
        },
    )?;
    bytes.extend_from_slice(&summary(patch));
    Ok(bytes)
}

fn cover_letter(
    repo: &Repository,
    series: &Series,
    patches: &[MailPatch],
    (first_parent, tip): (Option<rgit_core::ObjectId>, rgit_core::ObjectId),
    settings: &[rgit_core::store::config_stack::Setting],
    committer: &rgit_core::write::Signature,
    thread: Vec<u8>,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if series.zero_commit {
        writeln!(
            bytes,
            "From {} Mon Sep 17 00:00:00 2001",
            rgit_core::ObjectId::null(tip.kind())
        )?;
    } else {
        writeln!(bytes, "From {tip} Mon Sep 17 00:00:00 2001")?;
    }
    bytes.extend_from_slice(&thread);
    bytes.extend_from_slice(&sender(&committer.name, &committer.email)?);
    writeln!(
        bytes,
        "Date: {}",
        person_date(
            &committer.name,
            &committer.email,
            committer.seconds,
            committer.offset_minutes
        )?
    )?;
    let prefix = series.subject_prefix(series.first - 1, series.last);
    bytes.write_all(&subject_header(prefix.as_bytes(), b"*** SUBJECT HERE ***")?)?;
    bytes.push(b'\n');
    let headers = bytes;
    let mut bytes = b"\n*** BLURB HERE ***\n\n".to_vec();
    // Shortlog: authors by name, each with subjects oldest first.
    let mut authors: std::collections::BTreeMap<Vec<u8>, Vec<Vec<u8>>> = Default::default();
    for patch in patches {
        let commit = Commit::parse(&patch.commit, patch.id.kind())?;
        authors
            .entry(commit.author.name.to_vec())
            .or_default()
            .push(pretty::subject(commit.message));
    }
    for (index, (name, subjects)) in authors.iter().enumerate() {
        if index > 0 {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(name);
        writeln!(bytes, " ({}):", subjects.len())?;
        for subject in subjects {
            wrap_shortlog(&mut bytes, subject);
        }
    }
    let linear = patches.windows(2).all(|pair| {
        Commit::parse(&pair[1].commit, pair[1].id.kind())
            .ok()
            .and_then(|c| c.parents.first().copied())
            == Some(pair[0].id)
    });
    if linear {
        bytes.push(b'\n');
        let (stats, patch) =
            repo.series_diff_with_renames(first_parent, tip, Some(settings), series.renames)?;
        bytes.extend_from_slice(&diffstat(stats, &patch)?);
        bytes.push(b'\n');
    } else {
        bytes.push(b'\n');
    }
    if let Some(base) = &series.base {
        bytes.push(b'\n');
        bytes.extend_from_slice(base);
    }
    series.sign(&mut bytes);
    let mut message = headers;
    if !bytes.is_ascii() {
        message.extend_from_slice(MIME);
    }
    message.extend_from_slice(&bytes);
    Ok(message)
}

const MIME: &[u8] =
    b"MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n";

/// Shortlog entries wrap at 72 columns, indented by two and continued by four.
fn wrap_shortlog(out: &mut Vec<u8>, subject: &[u8]) {
    const WIDTH: usize = 72;
    let mut column = 2;
    out.extend_from_slice(b"  ");
    let mut first = true;
    for word in subject
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
    {
        if !first && column + 1 + word.len() > WIDTH {
            out.extend_from_slice(b"\n    ");
            column = 4;
        } else if !first {
            out.push(b' ');
            column += 1;
        }
        out.extend_from_slice(word);
        column += word.len();
        first = false;
    }
    out.push(b'\n');
}

fn render(
    patch: MailPatch,
    number: usize,
    total: usize,
    series: &Series,
    thread: Vec<u8>,
    attach_base: bool,
    abbreviations: &mut rgit_core::log_show::Abbreviations,
) -> Result<(String, Vec<u8>)> {
    let commit = Commit::parse(&patch.commit, patch.id.kind())?;
    let subject = pretty::subject(commit.message);
    let slug = sanitized_subject(&subject);
    let name = series.file_name(number, if slug.is_empty() { "patch" } else { &slug });
    let mut bytes = Vec::new();
    if series.zero_commit {
        writeln!(
            bytes,
            "From {} Mon Sep 17 00:00:00 2001",
            rgit_core::ObjectId::null(patch.id.kind())
        )?;
    } else {
        writeln!(bytes, "From {} Mon Sep 17 00:00:00 2001", patch.id)?;
    }
    bytes.extend_from_slice(&thread);
    bytes.extend_from_slice(&sender(commit.author.name, commit.author.email)?);
    writeln!(
        bytes,
        "Date: {}",
        mail_date(&pretty::date(&commit.author, false))?
    )?;
    let prefix = series.subject_prefix(number, total);
    bytes.write_all(&subject_header(prefix.as_bytes(), &subject)?)?;
    bytes.push(b'\n');
    if !commit.message.is_ascii() {
        bytes.write_all(MIME)?;
    }
    bytes.push(b'\n');
    let message = commit.message.trim_ascii_start();
    let mut lines = message.split_inclusive(|&b| b == b'\n');
    for line in lines.by_ref() {
        if line.trim_ascii().is_empty() {
            break;
        }
    }
    // Like Git's default (non-mboxrd) output, body lines are not quoted.
    let mut body = Vec::new();
    for line in lines {
        body.extend_from_slice(line);
    }
    if !body.is_empty() && !body.ends_with(b"\n") {
        body.push(b'\n');
    }
    if let Some(signoff) = &series.signoff {
        let mut message = [subject.as_slice(), b"\n\n", &body].concat();
        message = rgit_core::trailers::interpret(
            &message,
            &rgit_core::trailers::Options {
                additions: vec![rgit_core::trailers::Addition {
                    input: signoff.clone(),
                    rule: rgit_core::trailers::Rule {
                        position: Some(rgit_core::trailers::Where::End),
                        exists: Some(rgit_core::trailers::Exists::DifferentNeighbor),
                        add_missing: Some(true),
                    },
                }],
                ..Default::default()
            },
            &rgit_core::trailers::Config::default(),
        )?;
        body = message[subject.len()..].trim_ascii().to_vec();
        body.push(b'\n');
    }
    bytes.extend_from_slice(&body);
    let empty_diff = patch.stats.is_empty() && patch.patch.is_empty();
    if !empty_diff {
        if series.stat {
            bytes.write_all(b"---\n")?;
            bytes.extend_from_slice(&diffstat(patch.stats, &patch.patch)?);
        }
        bytes.push(b'\n');
        if series.full_index {
            bytes.extend_from_slice(&patch.patch);
        } else {
            bytes.extend_from_slice(&abbreviate_index(&patch.patch, abbreviations)?);
        }
    }
    if attach_base && let Some(base) = &series.base {
        bytes.push(b'\n');
        bytes.extend_from_slice(base);
    }
    series.sign(&mut bytes);
    Ok((name, bytes))
}

fn am(directory: &Path, args: &Am, overrides: &[OsString], out: &mut impl Write) -> Result<()> {
    let repo = Repository::discover_scripting(directory)?;
    if let Some(mode) = &args.extra.show_current_patch {
        out.write_all(&repo.am_current_patch(mode == "diff")?)?;
        return Ok(());
    }
    if args.extra.keep
        || args.extra.committer_date_is_author_date
        || args.extra.ignore_date
        || args
            .extra
            .patch_format
            .as_deref()
            .is_some_and(|format| format != "mbox")
    {
        return Err("unsupported am metadata or mailbox format option".into());
    }
    let settings = crate::external_git::settings(directory, Some(&repo), overrides)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let committer = crate::identity_with_stack(&repo, "COMMITTER", now, &settings)?;
    let config = |name: &[u8]| -> Option<bool> {
        crate::external_git::setting(&settings, b"am", None, name).map(|setting| {
            !matches!(
                setting
                    .entry
                    .value
                    .as_deref()
                    .map(<[u8]>::to_ascii_lowercase)
                    .as_deref(),
                Some(b"false" | b"no" | b"off" | b"0" | b"")
            )
        })
    };
    let choose = |yes: bool, no: bool, key: &[u8]| {
        if no {
            false
        } else {
            yes || config(key) == Some(true)
        }
    };
    let options = rgit_core::write::AmOptions {
        whitespace: match args.action.whitespace.as_deref() {
            None | Some("nowarn") => rgit_core::write::AmWhitespace::Preserve,
            Some("warn") => rgit_core::write::AmWhitespace::Warn,
            Some("fix" | "strip") => rgit_core::write::AmWhitespace::Fix,
            Some("error" | "error-all") => rgit_core::write::AmWhitespace::Reject,
            Some(other) => {
                return Err(format!("invalid value for '--whitespace': '{other}'").into());
            }
        },
        three_way: choose(args.patch.three_way, args.patch.no_three_way, b"threeway"),
        keep_cr: choose(args.patch.keep_cr, args.patch.no_keep_cr, b"keepcr"),
        scissors: args.patch.scissors && !args.patch.no_scissors,
        signoff: args.message.signoff && !args.extra.no_signoff,
        message_id: choose(
            args.message.message_id,
            args.message.no_message_id,
            b"messageid",
        ),
        empty: match args.message.empty.as_deref() {
            None | Some("stop" | "die") => rgit_core::write::AmEmpty::Stop,
            Some("drop") => rgit_core::write::AmEmpty::Drop,
            Some("keep") => rgit_core::write::AmEmpty::Keep,
            Some(other) => return Err(format!("invalid value for '--empty': '{other}'").into()),
        },
        allow_empty: args.action.allow_empty,
    };
    let mut input = Vec::new();
    let action = if args.action.resume || args.action.allow_empty {
        AmAction::Continue
    } else if args.action.skip {
        AmAction::Skip
    } else if args.action.abort {
        AmAction::Abort
    } else if args.action.quit {
        AmAction::Quit
    } else {
        for source in sources(directory, &args.message.files)? {
            input.extend_from_slice(&source);
            if !input.ends_with(b"\n") {
                input.push(b'\n');
            }
        }
        AmAction::Start(&input)
    };
    use rgit_core::write::{Hook, HookRunner};
    let no_verify = args.action.no_verify && !args.action.verify;
    let hooks = if no_verify || args.action.abort || args.action.quit {
        None
    } else {
        Some(crate::external_git::Hooks::new(
            &repo,
            directory,
            overrides,
            &[Hook::ApplypatchMsg, Hook::PreApplypatch],
        )?)
    };
    let mut progress = Vec::new();
    let mut ws_issues = 0usize;
    let is_quiet = args.action.quiet.is_quiet();
    let result = repo.am_with_callbacks(
        action,
        &committer,
        hooks.as_ref().map(|runner| runner as &dyn HookRunner),
        options,
        |subject| {
            if !is_quiet {
                progress.extend_from_slice(b"Applying: ");
                progress.extend_from_slice(subject);
                progress.push(b'\n');
            }
        },
        || {
            diagnostic!(
                "warning: Patch sent with format=flowed; space at the end of lines might be lost."
            )
        },
        |issue| {
            ws_issues += 1;
            if ws_issues <= 5 {
                let _ = apply::diagnostic(".git/rebase-apply/patch", issue);
            }
        },
    );
    if ws_issues > 0 {
        let noun = if ws_issues == 1 { "line" } else { "lines" };
        let verb = if ws_issues == 1 { "adds" } else { "add" };
        diagnostic!("warning: {ws_issues} {noun} {verb} whitespace errors.");
    }
    out.write_all(&progress)?;
    result?;
    Ok(())
}

/// Separator between `-o <dir>` and the emitted patch filename: avoids
/// doubling a trailing separator and uses `\` for Windows verbatim (`\\?\`)
/// paths, where Win32 disables `/` normalization.
fn output_dir_separator(dir: &[u8], windows: bool) -> &'static [u8] {
    if windows && dir.starts_with(br"\\?\") {
        if dir.ends_with(b"\\") { b"" } else { b"\\" }
    } else if dir.ends_with(b"/") || (windows && dir.ends_with(b"\\")) {
        b""
    } else {
        b"/"
    }
}

#[cfg(test)]
mod tests {
    use super::{output_dir_separator, summary};

    #[test]
    fn output_dir_separator_handles_trailing_separators_and_windows_verbatim_paths() {
        assert_eq!(output_dir_separator(b"out", false), b"/");
        assert_eq!(output_dir_separator(b"out/", false), b"");
        assert_eq!(output_dir_separator(br"C:\out", true), b"/");
        assert_eq!(output_dir_separator(br"C:\out\", true), b"");
        assert_eq!(output_dir_separator(br"\\?\C:\out", true), b"\\");
        assert_eq!(output_dir_separator(br"\\?\C:\out\", true), b"");
    }

    #[test]
    fn summary_handles_rename_with_mode_change_pure_chmod_and_quoted_paths() {
        let patch = concat!(
            "diff --git a/b.txt b/b.txt\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/a.txt b/longer_renamed_name.txt\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "similarity index 100%\n",
            "rename from a.txt\n",
            "rename to longer_renamed_name.txt\n",
            "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n",
            "new file mode 100644\n",
        )
        .as_bytes();
        let expected = concat!(
            " mode change 100644 => 100755 b.txt\n",
            " rename a.txt => longer_renamed_name.txt (100%)\n",
            " mode change 100644 => 100755\n",
            " create mode 100644 \"caf\\303\\251.txt\"\n",
        )
        .as_bytes();
        assert_eq!(summary(patch), expected);
    }
}
