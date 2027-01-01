//! Maintainer commands built on the history, diff and transport engines:
//! `fmt-merge-msg`, `whatchanged`, `show-branch` and `request-pull`, plus
//! the `SQUASH_MSG` body for `merge --squash`.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap},
    ffi::OsString,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    BStr, DiffRequest, DiffSource, GraphLimits, ObjectId, ObjectKind, Repository,
    SimilarityOptions,
    diff_options::{ContentDiff, DiffFilter},
    diff_plumbing::{TreeDiffInput, TreeDiffOptions},
    log_show::{Commit, Decorate, HistoryDiff, HistoryOptions, commit_subject},
    mailmap::Mailmap,
    rev_list::RevListOptions,
    shortlog::ShortlogOptions,
};

use crate::{Command, Result, external_git, os_bytes, pretty, write_entry_path};

const INPUT_LIMIT: u64 = 16 * 1024 * 1024;
const SHOW_BRANCH_HEADS: usize = 25;
const SHOW_BRANCH_COMMITS: usize = 100_000;

#[derive(Subcommand)]
#[command(defer = true)]
pub enum PowerCommand {
    /// Produce a merge commit message from FETCH_HEAD-style records.
    FmtMergeMsg(Box<FmtMergeMsgArgs>),
    /// Show non-merge commits with the raw changes each introduces.
    Whatchanged(Box<WhatchangedArgs>),
    /// Show branches and the commits that distinguish them.
    ShowBranch(Box<ShowBranchArgs>),
    /// Summarize the changes between two commits for an upstream maintainer.
    RequestPull(Box<RequestPullArgs>),
}

#[derive(Args)]
pub struct FmtMergeMsgArgs {
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "20", overrides_with = "no_log")]
    log: Option<usize>,
    #[arg(long, overrides_with = "log")]
    no_log: bool,
    #[arg(short = 'm', long = "message")]
    message: Option<OsString>,
    #[arg(short = 'F', long = "file")]
    file: Option<PathBuf>,
    #[arg(long)]
    into_name: Option<OsString>,
}

#[derive(Args)]
pub struct WhatchangedArgs {
    #[command(flatten)]
    pretty: pretty::PrettyArgs,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    /// Accepted for C Git compatibility; rgit does not require it.
    #[arg(long = "i-still-use-this")]
    _confirmed: bool,
    #[arg(short = 'n', long)]
    max_count: Option<usize>,
    revisions: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct ShowBranchArgs {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long, conflicts_with = "independent")]
    merge_base: bool,
    #[arg(long)]
    independent: bool,
    #[arg(short = 'a', long)]
    all: bool,
    #[arg(short = 'r', long)]
    remotes: bool,
    #[arg(long)]
    list: bool,
    #[arg(long)]
    current: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "1", allow_negative_numbers = true)]
    more: Option<i64>,
    #[arg(long)]
    no_name: bool,
    #[arg(long)]
    sha1_name: bool,
    #[arg(long)]
    sparse: bool,
    refs: Vec<OsString>,
}

#[derive(Args)]
pub struct RequestPullArgs {
    #[arg(short = 'p')]
    patch: bool,
    start: OsString,
    url: OsString,
    end: Option<OsString>,
}

pub(crate) fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::Power(command) = command else {
        return Ok(None);
    };
    let code = match command {
        PowerCommand::FmtMergeMsg(args) => fmt_merge_msg(directory, overrides, args, out)?,
        PowerCommand::Whatchanged(args) => whatchanged(directory, overrides, args, out)?,
        PowerCommand::ShowBranch(args) => show_branch(directory, overrides, args, out)?,
        PowerCommand::RequestPull(args) => request_pull(directory, overrides, args, out)?,
    };
    out.flush()?;
    Ok(Some(code))
}

/// Parse pretty options as `log` would, for internally rendered logs.
#[derive(clap::Parser)]
#[command(name = "pretty")]
struct PrettyOnly {
    #[command(flatten)]
    pretty: pretty::PrettyArgs,
}

fn pretty_args(args: &[&str]) -> Result<pretty::PrettyArgs> {
    use clap::Parser;
    let parsed = PrettyOnly::try_parse_from(std::iter::once("pretty").chain(args.iter().copied()))?;
    Ok(parsed.pretty)
}

fn history_options(paths: &[Vec<u8>], walk: RevListOptions) -> HistoryOptions<'_> {
    HistoryOptions {
        walk,
        filters: Default::default(),
        paths,
        diff: HistoryDiff::None,
        similarity: SimilarityOptions::default(),
        graph: false,
        show_pulls: false,
        find_object: None,
        show_trees: false,
        pickaxe: None,
        pickaxe_regex: false,
        pickaxe_lines: None,
        line_trace: None,
        pickaxe_all: false,
        follow: false,
        decorate: Decorate::No,
        abbreviation: None,
    }
}

/// `Squashed commit of the following:` followed by the medium log of the
/// commits the squash brings in, as `merge --squash` records in `SQUASH_MSG`.
pub(crate) fn squash_message(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    targets: &[OsString],
) -> Result<Vec<u8>> {
    let args = pretty_args(&["--no-color", "--no-mailmap"])?;
    let format = args.format(repo, directory, overrides, false)?;
    let mut revisions: Vec<&BStr> = vec![BStr::new(b"^HEAD")];
    for target in targets {
        revisions.push(os_bytes(target)?);
    }
    let history = repo.history_filtered_with_mailmap(
        &revisions,
        &history_options(&[], RevListOptions::default()),
        Some(format.mailmap()),
    )?;
    let mut message = b"Squashed commit of the following:\n\n".to_vec();
    pretty::history(
        &mut message,
        &history,
        &format,
        false,
        pretty::StatFormat::Full,
        &mut None,
    )?;
    Ok(message)
}

pub(crate) fn read_bounded(reader: impl Read, what: &str) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(INPUT_LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > INPUT_LIMIT {
        return Err(format!("{what} exceeds 16 MiB").into());
    }
    Ok(data)
}

fn identity_name(
    repo: &Repository,
    settings: &[rgit_core::store::config_stack::Setting],
    role: &str,
) -> Result<Vec<u8>> {
    if let Some(value) = rgit_core::environment::var_os(format!("GIT_{role}_NAME")) {
        return Ok(os_bytes(&value)?.to_vec());
    }
    Ok(external_git::setting(settings, b"user", None, b"name")
        .and_then(|setting| setting.entry.value.clone())
        .or_else(|| repo.config_bytes("user.name"))
        .unwrap_or_default())
}

fn peel_commit(repo: &Repository, id: &[u8]) -> Result<ObjectId> {
    let mut spec = id.to_vec();
    spec.extend_from_slice(b"^{commit}");
    Ok(repo.resolve(BStr::new(&spec))?)
}

fn read_commit_data(repo: &Repository, id: ObjectId) -> Result<Vec<u8>> {
    Ok(repo.object_data(BStr::new(id.to_string().as_bytes()), ObjectKind::Commit)?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadKind {
    Branch,
    Remote,
    Tag,
    Generic,
    /// No ` of <source>`: the description is its own source and label.
    Whole,
}

struct MergeHead {
    id: ObjectId,
    commit: ObjectId,
    description: Vec<u8>,
    kind: HeadKind,
    /// The quoted name, or the generic text before ` of `.
    name: Vec<u8>,
    source: Vec<u8>,
}

impl MergeHead {
    fn parse(repo: &Repository, line: &[u8]) -> Result<Option<Self>> {
        let mut fields = line.splitn(3, |&byte| byte == b'\t');
        let (Some(hex), Some(flag), Some(description)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err("fmt-merge-msg: malformed input line".into());
        };
        if flag == b"not-for-merge" {
            return Ok(None);
        }
        if !flag.is_empty() {
            return Err("fmt-merge-msg: malformed merge flag".into());
        }
        let id = ObjectId::from_hex(hex)?;
        if id.to_string().len() != hex.len() || id.kind() != repo.object_hash() {
            return Err("fmt-merge-msg: object ID does not match the repository hash".into());
        }
        let commit = peel_commit(repo, hex)?;
        let quoted = |text: &[u8], prefix: &[u8]| -> Option<Vec<u8>> {
            let rest = text.strip_prefix(prefix)?.strip_prefix(b"'")?;
            rest.strip_suffix(b"'")
                .filter(|name| !name.contains(&b'\''))
                .map(<[u8]>::to_vec)
        };
        let split = description.windows(4).position(|window| window == b" of ");
        let (kind, name, source) = match split {
            None => (HeadKind::Whole, description.to_vec(), description.to_vec()),
            Some(at) => {
                let (front, source) = (&description[..at], description[at + 4..].to_vec());
                if let Some(name) = quoted(front, b"branch ") {
                    (HeadKind::Branch, name, source)
                } else if let Some(name) = quoted(front, b"remote-tracking branch ") {
                    (HeadKind::Remote, name, source)
                } else if let Some(name) = quoted(front, b"tag ") {
                    (HeadKind::Tag, name, source)
                } else {
                    (HeadKind::Generic, front.to_vec(), source)
                }
            }
        };
        Ok(Some(Self {
            id,
            commit,
            description: description.to_vec(),
            kind,
            name,
            source,
        }))
    }

    fn local(&self) -> bool {
        self.source == b"."
    }

    fn label(&self) -> Vec<u8> {
        let quoted = || [b"'".as_slice(), &self.name, b"' of ", &self.source].concat();
        match self.kind {
            HeadKind::Whole => self.description.clone(),
            HeadKind::Branch | HeadKind::Remote if self.local() => self.name.clone(),
            HeadKind::Branch | HeadKind::Remote => quoted(),
            HeadKind::Tag if self.local() => [b"tag '".as_slice(), &self.name, b"'"].concat(),
            HeadKind::Tag => [b"tag '".as_slice(), &self.name, b"' of ", &self.source].concat(),
            HeadKind::Generic => self.source.clone(),
        }
    }
}

fn join_list(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(if index + 1 == items.len() {
                b" and "
            } else {
                b", "
            });
        }
        out.extend_from_slice(item);
    }
    out
}

fn merge_title(heads: &[MergeHead]) -> Vec<u8> {
    let mut sources: Vec<&[u8]> = Vec::new();
    for head in heads {
        if !sources.contains(&head.source.as_slice()) {
            sources.push(&head.source);
        }
    }
    let mut parts = Vec::new();
    for source in sources {
        let members: Vec<_> = heads.iter().filter(|head| head.source == source).collect();
        if members.iter().any(|head| head.kind == HeadKind::Whole) {
            parts.push(source.to_vec());
            continue;
        }
        let mut groups = Vec::new();
        for (kind, one, many) in [
            (HeadKind::Branch, "branch ", "branches "),
            (
                HeadKind::Remote,
                "remote-tracking branch ",
                "remote-tracking branches ",
            ),
            (HeadKind::Tag, "tag ", "tags "),
            (HeadKind::Generic, "commit ", "commits "),
        ] {
            let items: Vec<Vec<u8>> = members
                .iter()
                .filter(|head| head.kind == kind)
                .map(|head| match kind {
                    HeadKind::Generic => head.name.clone(),
                    _ => [b"'".as_slice(), &head.name, b"'"].concat(),
                })
                .collect();
            if !items.is_empty() {
                let prefix = if items.len() == 1 { one } else { many };
                groups.push([prefix.as_bytes(), &join_list(&items)].concat());
            }
        }
        let mut part = groups.join(b", ".as_slice());
        if source != b"." {
            part.extend_from_slice(b" of ");
            part.extend_from_slice(source);
        }
        parts.push(part);
    }
    [b"Merge ".as_slice(), &parts.join(b"; ".as_slice())].concat()
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| glob(rest, &text[skip..])),
        Some((&byte, rest)) => text.first() == Some(&byte) && glob(rest, &text[1..]),
    }
}

fn tag_message(repo: &Repository, head: &MergeHead) -> Result<Option<Vec<u8>>> {
    let hex = head.id.to_string();
    if head.kind != HeadKind::Tag
        || repo.object_info(BStr::new(hex.as_bytes()))?.kind != ObjectKind::Tag
    {
        return Ok(None);
    }
    let data = repo.object_data(BStr::new(hex.as_bytes()), ObjectKind::Tag)?;
    let body = data
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(&[][..], |at| &data[at + 2..]);
    let body = body
        .windows(b"-----BEGIN ".len())
        .position(|window| window == b"-----BEGIN ")
        .filter(|&at| at == 0 || body[at - 1] == b'\n')
        .map_or(body, |at| &body[..at]);
    let mut body = body.to_vec();
    if !body.is_empty() && !body.ends_with(b"\n") {
        body.push(b'\n');
    }
    Ok(Some(body))
}

/// `# By` and `# Via` lines. Authors are counted over the merged non-merge
/// commits; committers over the first (1 + merges) commits in walk order.
fn credits(authors: &[Vec<u8>], committers: &[Vec<u8>], merger: (&[u8], &[u8]), out: &mut Vec<u8>) {
    fn people(names: &[Vec<u8>], me: &[u8], label: &[u8], out: &mut Vec<u8>) {
        let mut counts = BTreeMap::<&[u8], usize>::new();
        for name in names {
            *counts.entry(name).or_default() += 1;
        }
        let mut ranked: Vec<_> = counts.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        match ranked.as_slice() {
            [] => return,
            [(name, _)] if *name == me => return,
            [(name, _)] => {
                out.extend_from_slice(label);
                out.extend_from_slice(name);
            }
            [(first, a), (second, b)] => {
                out.extend_from_slice(label);
                out.extend_from_slice(first);
                out.extend_from_slice(format!(" ({a}) and ").as_bytes());
                out.extend_from_slice(second);
                out.extend_from_slice(format!(" ({b})").as_bytes());
            }
            [(first, a), ..] => {
                out.extend_from_slice(label);
                out.extend_from_slice(first);
                out.extend_from_slice(format!(" ({a}) and others").as_bytes());
            }
        }
        out.push(b'\n');
    }
    people(authors, merger.0, b"# By ", out);
    people(committers, merger.1, b"# Via ", out);
}

fn fmt_merge_msg(
    directory: &Path,
    overrides: &[OsString],
    args: &FmtMergeMsgArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let input = match &args.file {
        Some(path) => read_bounded(std::fs::File::open(directory.join(path))?, "merge input")?,
        None => read_bounded(crate::runner::stdin(), "merge input")?,
    };
    let settings = external_git::settings(directory, Some(&repo), overrides)?;
    let limit = merge_log_limit(&settings, args.log, args.no_log)?;
    let mut heads = Vec::new();
    for line in input.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(head) = MergeHead::parse(&repo, line)? {
            heads.push(head);
        }
    }
    let heads = independent_heads(&repo, heads)?;
    if heads.is_empty() {
        // An explicit title is still printed when nothing is left to merge.
        if let Some(text) = &args.message {
            let mut text = os_bytes(text)?.to_vec();
            while text.ends_with(b"\n") {
                text.pop();
            }
            text.push(b'\n');
            out.write_all(&text)?;
        }
        return Ok(0);
    }
    let mut message = if let Some(text) = &args.message {
        let mut text = os_bytes(text)?.to_vec();
        while text.ends_with(b"\n") {
            text.pop();
        }
        text
    } else {
        let mut title = merge_title(&heads);
        let branch = match &args.into_name {
            Some(name) => Some(os_bytes(name)?.to_vec()),
            None => repo.current_branch()?,
        };
        append_destination(&settings, branch, &mut title);
        title
    };
    message.push(b'\n');
    let tags = heads
        .iter()
        .map(|head| Ok(tag_message(&repo, head)?.map(|body| (head, body))))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    match tags.as_slice() {
        [] => {}
        [(_, body)] => {
            message.push(b'\n');
            message.extend_from_slice(body);
        }
        many => {
            message.push(b'\n');
            for (head, body) in many {
                message.extend_from_slice(b"\n# ");
                message.extend_from_slice(&head.description);
                message.push(b'\n');
                message.extend_from_slice(body);
            }
        }
    }
    append_merge_log(&repo, &settings, &heads, limit, &mut message)?;
    out.write_all(&message)?;
    Ok(0)
}

fn independent_heads(repo: &Repository, heads: Vec<MergeHead>) -> Result<Vec<MergeHead>> {
    // A head reachable from another listed head adds nothing to the merge.
    let mut redundant = vec![false; heads.len()];
    for (index, head) in heads.iter().enumerate() {
        for (other_index, other) in heads.iter().enumerate() {
            if index != other_index
                && head.commit != other.commit
                && repo.is_ancestor(
                    BStr::new(head.commit.to_string().as_bytes()),
                    BStr::new(other.commit.to_string().as_bytes()),
                    GraphLimits::default(),
                )?
            {
                redundant[index] = true;
                break;
            }
        }
    }
    // Heads HEAD already contains (other than HEAD itself) are merged.
    if let Ok(head) = repo.resolve(BStr::new(b"HEAD")) {
        let head_hex = head.to_string();
        for (index, candidate) in heads.iter().enumerate() {
            if !redundant[index]
                && candidate.commit != head
                && repo.is_ancestor(
                    BStr::new(candidate.commit.to_string().as_bytes()),
                    BStr::new(head_hex.as_bytes()),
                    GraphLimits::default(),
                )?
            {
                redundant[index] = true;
            }
        }
    }
    let heads: Vec<_> = heads
        .into_iter()
        .zip(redundant)
        .filter_map(|(head, redundant)| (!redundant).then_some(head))
        .collect();
    Ok(heads)
}

fn append_destination(
    settings: &[rgit_core::store::config_stack::Setting],
    branch: Option<Vec<u8>>,
    title: &mut Vec<u8>,
) {
    let suppress: Vec<Vec<u8>> = {
        let mut patterns = Vec::new();
        let mut configured = false;
        for setting in settings.iter().filter(|setting| {
            rgit_core::store::config_stack::matches_key(&setting.entry, b"merge.suppressdest")
                .unwrap_or(false)
        }) {
            configured = true;
            match setting.entry.value.as_deref() {
                Some(b"") | None => patterns.clear(),
                Some(value) => patterns.push(value.to_vec()),
            }
        }
        if configured {
            patterns
        } else {
            vec![b"main".to_vec(), b"master".to_vec()]
        }
    };
    let destination = branch.unwrap_or_else(|| b"HEAD".to_vec());
    if !suppress.iter().any(|pattern| glob(pattern, &destination)) {
        title.extend_from_slice(b" into ");
        title.extend_from_slice(&destination);
    }
}

pub(crate) fn merge_log_limit(
    settings: &[rgit_core::store::config_stack::Setting],
    log: Option<usize>,
    no_log: bool,
) -> Result<usize> {
    Ok(if no_log {
        0
    } else if let Some(limit) = log {
        limit
    } else {
        match external_git::setting(settings, b"merge", None, b"log") {
            None => 0,
            Some(setting) => match setting
                .entry
                .value
                .as_deref()
                .and_then(|value| std::str::from_utf8(value).ok())
                .and_then(|value| value.trim().parse::<usize>().ok())
            {
                Some(count) => count,
                None if setting.entry.boolean()? => 20,
                None => 0,
            },
        }
    })
}

pub(crate) fn local_merge_log(
    repo: &Repository,
    settings: &[rgit_core::store::config_stack::Setting],
    targets: &[&[u8]],
    limit: usize,
    message: &mut Vec<u8>,
) -> Result<()> {
    let mut heads = Vec::new();
    for &name in targets {
        let commit = peel_commit(repo, name)?;
        heads.push(MergeHead {
            id: commit,
            commit,
            kind: HeadKind::Branch,
            name: name.to_vec(),
            source: b".".to_vec(),
            description: Vec::new(),
        });
    }
    let heads = independent_heads(repo, heads)?;
    if message.is_empty() {
        *message = merge_title(&heads);
        append_destination(settings, repo.current_branch()?, message);
        message.push(b'\n');
    }
    append_merge_log(repo, settings, &heads, limit, message)
}

fn append_merge_log(
    repo: &Repository,
    settings: &[rgit_core::store::config_stack::Setting],
    heads: &[MergeHead],
    limit: usize,
    message: &mut Vec<u8>,
) -> Result<()> {
    if limit > 0 {
        let merger = (
            identity_name(repo, settings, "AUTHOR")?,
            identity_name(repo, settings, "COMMITTER")?,
        );
        let head_exists = repo.resolve(BStr::new(b"HEAD")).is_ok();
        for head in heads {
            let hex = head.commit.to_string();
            let mut revisions = vec![BStr::new(hex.as_bytes())];
            if head_exists {
                revisions.push(BStr::new(b"^HEAD"));
            }
            let listed = repo.rev_list(
                &revisions,
                &RevListOptions::default(),
                GraphLimits::default(),
            )?;
            let (mut authors, mut committers, mut subjects) = (Vec::new(), Vec::new(), Vec::new());
            let mut merges = 0usize;
            let mut commits = Vec::with_capacity(listed.commits.len());
            for row in &listed.commits {
                let data = read_commit_data(repo, row.id)?;
                let commit = Commit::parse(&data, repo.object_hash())?;
                let merge = commit.parents.len() > 1;
                merges += usize::from(merge);
                commits.push(commit.committer.name.to_vec());
                if !merge {
                    authors.push(commit.author.name.to_vec());
                    subjects.push(commit_subject(commit.message));
                }
            }
            committers.extend(commits.into_iter().take(merges + 1));
            let total = subjects.len();
            subjects.truncate(limit);
            message.push(b'\n');
            credits(&authors, &committers, (&merger.0, &merger.1), message);
            message.extend_from_slice(b"* ");
            message.extend_from_slice(&head.label());
            message.push(b':');
            if total > limit {
                message.extend_from_slice(format!(" ({total} commits)").as_bytes());
            }
            message.push(b'\n');
            for subject in &subjects {
                message.extend_from_slice(b"  ");
                message.extend_from_slice(subject);
                message.push(b'\n');
            }
            if total > limit {
                message.extend_from_slice(b"  ...\n");
            }
        }
    }
    Ok(())
}

fn whatchanged(
    directory: &Path,
    overrides: &[OsString],
    args: &WhatchangedArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let format = args.pretty.format(&repo, directory, overrides, false)?;
    let paths = crate::investigation::paths(&repo, directory, &args.paths)?;
    let revisions = args
        .revisions
        .iter()
        .map(|revision| os_bytes(revision))
        .collect::<Result<Vec<_>>>()?;
    let history = repo.history_filtered_with_mailmap(
        &revisions,
        &history_options(
            &paths,
            RevListOptions {
                no_merges: true,
                ..RevListOptions::default()
            },
        ),
        Some(format.mailmap()),
    )?;
    let mut shown = 0;
    for entry in &history {
        if args.max_count.is_some_and(|count| shown >= count) {
            break;
        }
        let hex = entry.id.to_string();
        let diff = repo.diff_tree(
            TreeDiffInput::Commit(BStr::new(hex.as_bytes())),
            &TreeDiffOptions {
                max_depth: None,
                similarity: Default::default(),
                recursive: true,
                stats: false,
                root: true,
                renames: None,
                paths: &paths,
                ..Default::default()
            },
        )?;
        if diff.rows.is_empty() {
            continue;
        }
        let mut block = Vec::new();
        if shown > 0 && format.separates() {
            block.push(b'\n');
        }
        pretty::history(
            &mut block,
            std::slice::from_ref(entry),
            &format,
            false,
            pretty::StatFormat::Full,
            &mut None,
        )?;
        if !args.quiet.is_quiet() {
            if !format.is_oneline() {
                block.push(b'\n');
            }
            for row in &diff.rows {
                let endpoint =
                    |side: Option<rgit_core::diff_plumbing::DiffEndpoint>| -> Result<(u32, String)> {
                        Ok(match side {
                            Some(side) if !side.id.is_null() => {
                                (side.mode, repo.abbreviate(side.id)?)
                            }
                            Some(side) => (side.mode, "0".repeat(7)),
                            None => (0, "0".repeat(7)),
                        })
                    };
                let ((old_mode, old), (new_mode, new)) = (endpoint(row.old)?, endpoint(row.new)?);
                write!(
                    block,
                    ":{old_mode:06o} {new_mode:06o} {old} {new} {}\t",
                    row.status as char
                )?;
                write_entry_path(&mut block, &row.path, false, false)?;
            }
        }
        out.write_all(&block)?;
        shown += 1;
    }
    Ok(0)
}

struct BranchCommit {
    parents: Vec<ObjectId>,
    time: i64,
    subject: Vec<u8>,
}

fn branch_commit(
    repo: &Repository,
    cache: &mut HashMap<ObjectId, BranchCommit>,
    id: ObjectId,
) -> Result<()> {
    if cache.contains_key(&id) {
        return Ok(());
    }
    if cache.len() >= SHOW_BRANCH_COMMITS {
        return Err("show-branch commit limit exceeded".into());
    }
    let data = read_commit_data(repo, id)?;
    let commit = Commit::parse(&data, repo.object_hash())?;
    cache.insert(
        id,
        BranchCommit {
            parents: commit.parents.clone(),
            time: commit.committer.seconds,
            subject: commit_subject(commit.message),
        },
    );
    Ok(())
}

fn show_branch(
    directory: &Path,
    overrides: &[OsString],
    args: &ShowBranchArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let use_color = args
        .color
        .mode(b"branch", directory, Some(&repo), overrides)?
        .enabled();
    let current = repo.current_branch()?;
    let mut tips: Vec<(Vec<u8>, ObjectId, bool)> = Vec::new();
    for spec in &args.refs {
        let name = os_bytes(spec)?.to_vec();
        let id = peel_commit(&repo, &name)?;
        let short = name.strip_prefix(b"refs/heads/").unwrap_or(&name);
        let is_current = current.as_deref() == Some(short);
        tips.push((name, id, is_current));
    }
    if args.refs.is_empty() || args.all || args.remotes {
        let mut refs: Vec<_> = repo
            .references()?
            .into_iter()
            .filter_map(|reference| {
                let local = reference.name.strip_prefix(b"refs/heads/");
                let remote = reference.name.strip_prefix(b"refs/remotes/");
                let wanted = match (local, remote) {
                    (Some(name), _) if !args.remotes || args.all => Some((name.to_vec(), true)),
                    (_, Some(name)) if args.remotes || args.all => Some((name.to_vec(), false)),
                    _ => None,
                }?;
                Some((reference.name.clone(), wanted, reference.id))
            })
            .collect();
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut names: BTreeSet<_> = tips.iter().map(|tip| tip.0.clone()).collect();
        for (_, (name, local), id) in refs {
            if !names.insert(name.clone()) {
                continue;
            }
            let is_current = local && current.as_deref() == Some(name.as_slice());
            tips.push((
                name,
                peel_commit(&repo, id.to_string().as_bytes())?,
                is_current,
            ));
        }
    }
    if args.current
        && let Some(branch) = &current
        && !tips.iter().any(|tip| tip.2)
    {
        let id = peel_commit(&repo, &[b"refs/heads/".as_slice(), branch].concat())?;
        tips.push((branch.clone(), id, true));
    }
    if tips.is_empty() {
        return Ok(0);
    }
    if tips.len() > SHOW_BRANCH_HEADS {
        return Err(format!("show-branch accepts at most {SHOW_BRANCH_HEADS} refs").into());
    }
    if args.merge_base || args.independent {
        let names: Vec<_> = tips.iter().map(|(name, _, _)| BStr::new(name)).collect();
        let ids = if args.merge_base {
            repo.octopus_merge_bases(&names, GraphLimits::default())?
        } else {
            repo.independent_commits(&names, GraphLimits::default())?
        };
        for id in &ids {
            writeln!(out, "{id}")?;
        }
        return Ok(u8::from(ids.is_empty()));
    }
    let mut cache = HashMap::new();
    for (_, id, _) in &tips {
        branch_commit(&repo, &mut cache, *id)?;
    }
    let subject = |cache: &HashMap<ObjectId, BranchCommit>, id: &ObjectId| -> Vec<u8> {
        cache
            .get(id)
            .map(|commit| commit.subject.clone())
            .unwrap_or_default()
    };
    let list = args.list || args.more.is_some_and(|more| more < 0);
    if list || tips.len() == 1 {
        for (name, id, is_current) in &tips {
            if tips.len() > 1 || list {
                let marker: &[u8] = if *is_current { b"* " } else { b"  " };
                if use_color && *is_current {
                    crate::terminal::paint(out, Some(b"\x1b[32m"), marker)?;
                } else {
                    out.write_all(marker)?;
                }
            }
            out.write_all(b"[")?;
            if use_color && *is_current {
                crate::terminal::paint(out, Some(b"\x1b[32m"), name)?;
            } else {
                out.write_all(name)?;
            }
            out.write_all(b"] ")?;
            out.write_all(&subject(&cache, id))?;
            out.write_all(b"\n")?;
        }
        return Ok(0);
    }
    let width = tips.len();
    let all = (1u32 << width) - 1;
    let mut flags: HashMap<ObjectId, u32> = HashMap::new();
    let mut queue = BinaryHeap::new();
    let mut queued = BTreeSet::new();
    let mut popped = Vec::new();
    let mut done = BTreeSet::new();
    let mut sequence = 0usize;
    for (index, (_, id, _)) in tips.iter().enumerate() {
        *flags.entry(*id).or_default() |= 1 << index;
        if queued.insert(*id) {
            queue.push((cache[id].time, Reverse(sequence), *id));
            sequence += 1;
        }
    }
    let mut extra = 1 + args.more.unwrap_or(0).max(0) as usize;
    while let Some(&(_, _, _)) = queue.peek() {
        let all_common = queue.iter().all(|(_, _, id)| flags[id] == all);
        if all_common {
            if extra == 0 {
                break;
            }
            extra -= 1;
        }
        let Some((_, _, id)) = queue.pop() else { break };
        popped.push(id);
        done.insert(id);
        let mark = flags[&id];
        let parents = cache[&id].parents.clone();
        for parent in parents {
            branch_commit(&repo, &mut cache, parent)?;
            let previous = flags.get(&parent).copied().unwrap_or(0);
            if previous | mark == previous {
                continue;
            }
            flags.insert(parent, previous | mark);
            if queued.insert(parent) {
                queue.push((cache[&parent].time, Reverse(sequence), parent));
                sequence += 1;
            } else if done.contains(&parent) {
                // A late flag reaches commits already shown below this one.
                let mut stack = vec![parent];
                while let Some(next) = stack.pop() {
                    let mark = flags[&next];
                    for grand in cache[&next].parents.clone() {
                        if done.contains(&grand) || queued.contains(&grand) {
                            let old = flags.get(&grand).copied().unwrap_or(0);
                            if old | mark != old {
                                flags.insert(grand, old | mark);
                                if done.contains(&grand) {
                                    stack.push(grand);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // Display in graph order: a commit follows all of its shown children,
    // and the most recently released parent is shown first.
    let members: BTreeSet<ObjectId> = popped.iter().copied().collect();
    let mut indegree: HashMap<ObjectId, usize> = HashMap::new();
    for id in &popped {
        for parent in &cache[id].parents {
            if members.contains(parent) {
                *indegree.entry(*parent).or_default() += 1;
            }
        }
    }
    // Starting points keep the walk's date order (first on top).
    let mut stack: Vec<ObjectId> = popped
        .iter()
        .filter(|id| indegree.get(*id).copied().unwrap_or(0) == 0)
        .rev()
        .copied()
        .collect();
    let mut ordered = Vec::with_capacity(popped.len());
    while let Some(id) = stack.pop() {
        ordered.push(id);
        for parent in &cache[&id].parents {
            if let Some(count) = indegree.get_mut(parent) {
                *count -= 1;
                if *count == 0 {
                    stack.push(*parent);
                }
            }
        }
    }
    // Output stops after the requested number of commits common to every tip.
    let mut commons = 1 + args.more.unwrap_or(0).max(0) as usize;
    let mut listed = Vec::new();
    for id in ordered {
        listed.push(id);
        if flags[&id] == all {
            commons -= 1;
            if commons == 0 {
                break;
            }
        }
    }
    let shown: Vec<ObjectId> = listed
        .iter()
        .copied()
        .filter(|id| args.sparse || cache[id].parents.len() < 2 || flags[id].count_ones() > 1)
        .collect();
    // Name first-parent chains from named commits in display order, then
    // the remaining parents as `<name>^<n>` with their own chains.
    let mut names: HashMap<ObjectId, (Vec<u8>, usize)> = HashMap::new();
    for (name, id, _) in &tips {
        names.entry(*id).or_insert_with(|| (name.clone(), 0));
    }
    let display = |(base, generation): &(Vec<u8>, usize)| -> Vec<u8> {
        match generation {
            0 => base.clone(),
            1 => [base.as_slice(), b"^"].concat(),
            n => [base.as_slice(), format!("~{n}").as_bytes()].concat(),
        }
    };
    let chain = |names: &mut HashMap<ObjectId, (Vec<u8>, usize)>, start: ObjectId| {
        let mut current = start;
        while let Some(name) = names.get(&current).cloned() {
            let Some(parent) = cache
                .get(&current)
                .and_then(|commit| commit.parents.first())
            else {
                break;
            };
            if names.contains_key(parent) || !members.contains(parent) {
                break;
            }
            names.insert(*parent, (name.0, name.1 + 1));
            current = *parent;
        }
    };
    for id in &listed {
        if names.contains_key(id) {
            chain(&mut names, *id);
        }
    }
    for id in &listed {
        let Some(name) = names.get(id).cloned() else {
            continue;
        };
        for (index, parent) in cache[id].parents.iter().enumerate().skip(1) {
            if names.contains_key(parent) || !members.contains(parent) {
                continue;
            }
            names.insert(
                *parent,
                (
                    [display(&name), format!("^{}", index + 1).into_bytes()].concat(),
                    0,
                ),
            );
            chain(&mut names, *parent);
        }
    }
    for (index, (name, id, is_current)) in tips.iter().enumerate() {
        out.write_all(" ".repeat(index).as_bytes())?;
        out.write_all(if *is_current { b"* [" } else { b"! [" })?;
        out.write_all(name)?;
        out.write_all(b"] ")?;
        out.write_all(&subject(&cache, id))?;
        out.write_all(b"\n")?;
    }
    out.write_all("-".repeat(width).as_bytes())?;
    out.write_all(b"\n")?;
    for id in &shown {
        let mark = flags[id];
        let merge = cache[id].parents.len() > 1;
        for (index, (_, _, is_current)) in tips.iter().enumerate() {
            out.write_all(if mark & (1 << index) == 0 {
                b" "
            } else if merge {
                b"-"
            } else if *is_current {
                b"*"
            } else {
                b"+"
            })?;
        }
        out.write_all(b" ")?;
        if !args.no_name {
            out.write_all(b"[")?;
            if args.sha1_name {
                out.write_all(repo.abbreviate(*id)?.as_bytes())?;
            } else if let Some(name) = names.get(id) {
                out.write_all(&display(name))?;
            } else {
                out.write_all(repo.abbreviate(*id)?.as_bytes())?;
            }
            out.write_all(b"] ")?;
        }
        out.write_all(&cache[id].subject)?;
        out.write_all(b"\n")?;
    }
    Ok(0)
}

fn format_pull_ref(refname: &[u8]) -> Vec<u8> {
    if refname == b"HEAD" {
        Vec::new()
    } else if let Some(branch) = refname.strip_prefix(b"refs/heads/") {
        branch.to_vec()
    } else if let Some(tag) = refname.strip_prefix(b"refs/tags/") {
        [b"tags/".as_slice(), tag].concat()
    } else {
        refname.to_vec()
    }
}

fn is_signature_header(line: &[u8]) -> bool {
    let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
    matches!(
        trimmed,
        b"-----BEGIN PGP SIGNATURE-----"
            | b"-----BEGIN PGP MESSAGE-----"
            | b"-----BEGIN SSH SIGNATURE-----"
            | b"-----BEGIN SIGNED MESSAGE-----"
    )
}

fn annotated_tag_body(repo: &Repository, id: ObjectId) -> Result<Option<Vec<u8>>> {
    let hex = id.to_string();
    if repo.object_info(BStr::new(hex.as_bytes()))?.kind != ObjectKind::Tag {
        return Ok(None);
    }
    let data = repo.object_data(BStr::new(hex.as_bytes()), ObjectKind::Tag)?;
    let body = data
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(&[][..], |at| &data[at + 2..]);
    let mut sig_at = None;
    let mut offset = 0usize;
    for raw_line in body.split_inclusive(|&byte| byte == b'\n') {
        let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        if is_signature_header(line) {
            sig_at = Some(offset);
            break;
        }
        offset += raw_line.len();
    }
    let body = sig_at.map_or(body, |at| &body[..at]);
    let trimmed = body.trim_ascii_end();
    let mut out = trimmed.to_vec();
    if !out.is_empty() {
        out.push(b'\n');
    }
    Ok(Some(out))
}

fn request_pull(
    directory: &Path,
    overrides: &[OsString],
    args: &RequestPullArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let end_spec = args.end.as_deref().map(os_bytes).transpose()?;
    let (local_end, remote_end) = match end_spec {
        Some(spec) => match spec.iter().position(|&byte| byte == b':') {
            Some(at) => (spec[..at].to_vec(), Some(spec[at + 1..].to_vec())),
            None => (spec.to_vec(), Some(spec.to_vec())),
        },
        None => (b"HEAD".to_vec(), None),
    };
    let start = peel_commit(&repo, os_bytes(&args.start)?)?;
    let local_id = repo.resolve(BStr::new(&local_end))?;
    let tag_body = annotated_tag_body(&repo, local_id)?;
    let end = if tag_body.is_some() {
        peel_commit(&repo, local_id.to_string().as_bytes())?
    } else {
        peel_commit(&repo, &local_end)?
    };
    let (start_hex, end_hex) = (start.to_string(), end.to_string());
    let bases = repo.merge_bases(
        BStr::new(start_hex.as_bytes()),
        BStr::new(end_hex.as_bytes()),
        GraphLimits::default(),
    )?;
    let base = *bases
        .first()
        .ok_or("No commits in common between the start and end")?;
    let url = os_bytes(&args.url)?;
    // Find the advertised ref that carries the end object (exact OID match so
    // annotated tags match remote tags and commits match remote branches/HEAD).
    let advertised = transport_refs(directory, overrides, url);
    let (found, fallback_ref) = match (&advertised, &remote_end) {
        (Err(_), _) => (None, None),
        (Ok(refs), Some(name)) => {
            let candidates: Vec<Vec<u8>> = if name.starts_with(b"refs/") {
                vec![name.clone()]
            } else {
                vec![
                    [b"refs/heads/".as_slice(), name].concat(),
                    [b"refs/tags/".as_slice(), name].concat(),
                    name.clone(),
                ]
            };
            let matched = refs
                .iter()
                .find(|(refname, id, _)| candidates.contains(refname) && *id == Some(local_id))
                .map(|(refname, _, _)| format_pull_ref(refname));
            let name_only = if matched.is_none() {
                refs.iter()
                    .find(|(refname, _, _)| candidates.contains(refname))
                    .map(|(refname, _, _)| format_pull_ref(refname))
            } else {
                None
            };
            (matched, name_only)
        }
        // Without <end>, only the remote HEAD is a match, shown unnamed.
        (Ok(refs), None) => (
            refs.iter()
                .any(|(name, id, peeled)| {
                    name == b"HEAD" && (*id == Some(local_id) || *peeled == Some(end))
                })
                .then(Vec::new),
            None,
        ),
    };
    let status = if found.is_none() {
        diagnostic!(
            "warn: No match for commit {end} found at {}",
            BStr::new(url)
        );
        let pushed = remote_end.as_deref().unwrap_or(b"HEAD");
        diagnostic!(
            "warn: Are you sure you pushed '{}' there?",
            BStr::new(pushed)
        );
        1
    } else {
        0
    };
    let shown_name = found
        .or(fallback_ref)
        .or(remote_end.map(|name| format_pull_ref(&name)))
        .unwrap_or_default();
    let summary = |id: ObjectId| -> Result<Vec<u8>> {
        let data = read_commit_data(&repo, id)?;
        let commit = Commit::parse(&data, repo.object_hash())?;
        Ok([
            b"  ".as_slice(),
            &commit_subject(commit.message),
            b" (",
            pretty::date(&commit.committer, true).as_bytes(),
            b")\n",
        ]
        .concat())
    };
    let mut text = Vec::new();
    write!(text, "The following changes since commit {base}:\n\n")?;
    text.extend_from_slice(&summary(base)?);
    text.extend_from_slice(b"\nare available in the Git repository at:\n\n  ");
    text.extend_from_slice(url);
    text.push(b' ');
    text.extend_from_slice(&shown_name);
    write!(text, "\n\nfor you to fetch changes up to {end}:\n\n")?;
    text.extend_from_slice(&summary(end)?);
    text.extend_from_slice(b"\n----------------------------------------------------------------\n");
    if let Some(tag_body) = &tag_body {
        text.extend_from_slice(tag_body);
        text.push(b'\n');
        text.extend_from_slice(
            b"----------------------------------------------------------------\n",
        );
    }
    let mailmap = Mailmap::from_config(&repo, directory, overrides, None, Some(b"log.mailmap"))?;
    crate::metadata_cli::report_mailmap_link(&mailmap);
    let range = format!("{base}..{end}");
    for group in repo.shortlog_grouped(
        &[BStr::new(range.as_bytes())],
        &ShortlogOptions {
            include_email: false,
            by_count: false,
            summary_only: false,
            groups: &[],
        },
        &mailmap,
        &rgit_core::trailers::Config::default(),
    )? {
        text.extend_from_slice(&group.author);
        writeln!(text, " ({}):", group.count)?;
        for subject in group.subjects {
            text.extend_from_slice(b"      ");
            text.extend_from_slice(&subject);
            text.push(b'\n');
        }
        text.push(b'\n');
    }
    append_diffstat(&repo, base, end, args.patch, &mut text)?;
    out.write_all(&text)?;
    Ok(status)
}

pub(super) fn append_diffstat(
    repo: &Repository,
    base: ObjectId,
    end: ObjectId,
    patch: bool,
    text: &mut Vec<u8>,
) -> Result<()> {
    let (base_hex, end_hex) = (base.to_string(), end.to_string());
    let filter = DiffFilter::default();
    let request = |style| DiffRequest {
        dirstat_changes: false,
        relative: b"",
        pickaxe: Default::default(),
        style,
        renames: Some(50),
        similarity: SimilarityOptions::default(),
        content: ContentDiff {
            abbreviation: Some(7),
            ..ContentDiff::default()
        },
        filter: &filter,
        order: Default::default(),
        raw: true,
        check: false,
        submodule: rgit_core::submodule::SubmoduleFormat::Short,
        ignore_submodules: None,
        whitespace: None,
        combined: rgit_core::Combined::default(),
    };
    let source = || {
        DiffSource::Trees(
            BStr::new(base_hex.as_bytes()),
            BStr::new(end_hex.as_bytes()),
        )
    };
    let stat = repo.diff_report(source(), &[], &request(HistoryDiff::Stat))?;
    pretty::diff_colored(text, &stat.diff, false)?;
    crate::diff_cli::write_summary(text, &stat.raw)?;
    if patch {
        let patch = repo.diff_report(source(), &[], &request(HistoryDiff::Patch))?;
        text.push(b'\n');
        text.extend_from_slice(&patch.diff.patch);
    }
    Ok(())
}

/// Advertised ref as (name, direct id, peeled id).
type AdvertisedRef = (Vec<u8>, Option<ObjectId>, Option<ObjectId>);

fn transport_refs(
    directory: &Path,
    overrides: &[OsString],
    url: &[u8],
) -> Result<Vec<AdvertisedRef>> {
    use rgit_core::transport;
    let repo = transport::TransportRepository::discover(directory).ok();
    let options = crate::transport_options(directory, Some(overrides))?;
    let refs = transport::ls_remote(repo.as_ref(), url, &options)?;
    Ok(refs
        .refs
        .into_iter()
        .map(|reference| {
            let id = reference
                .id
                .and_then(|id| ObjectId::from_hex(id.to_string().as_bytes()).ok());
            let peeled = reference
                .peeled
                .and_then(|id| ObjectId::from_hex(id.to_string().as_bytes()).ok());
            (reference.name, id, peeled)
        })
        .collect())
}
