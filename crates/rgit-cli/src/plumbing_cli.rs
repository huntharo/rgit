use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    plumbing::{ObjectReader, hash_input, parse_kind},
    write::{NoteEdit, RefAction, RefEdit, RefExpectation, RefLog},
};

use crate::{
    Command, Result, identity, integration_request, investigation, os_bytes, stripspace,
    worktree_prefix, write_entry_path,
};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum ObjectCommand {
    /// Read object metadata and contents.
    CatFile(Box<CatFile>),
    HashObject(Box<HashObject>),
    #[command(name = "mktree")]
    MkTree(Box<MkTree>),
    CommitTree(Box<CommitTree>),
    UpdateRef(Box<UpdateRef>),
    ForEachRef(Box<ForEachRef>),
    Grep(Box<Grep>),
    Notes(Box<Notes>),
}

#[derive(Args)]
pub struct HashObject {
    #[arg(short = 'w')]
    write: bool,
    #[arg(short = 't', default_value = "blob")]
    kind: String,
    #[arg(long, conflicts_with = "files")]
    stdin: bool,
    #[arg(required_unless_present = "stdin")]
    files: Vec<PathBuf>,
}

#[derive(Args)]
pub struct MkTree {
    #[arg(long)]
    missing: bool,
    #[arg(short = 'z')]
    nul: bool,
}

#[derive(Args)]
pub struct CommitTree {
    tree: OsString,
    #[arg(short = 'p')]
    parents: Vec<OsString>,
    #[arg(short = 'm')]
    messages: Vec<OsString>,
}

#[derive(Args)]
pub struct UpdateRef {
    #[arg(short = 'm')]
    reason: Option<OsString>,
    #[arg(short = 'd', conflicts_with = "stdin")]
    delete: bool,
    #[arg(long)]
    stdin: bool,
    #[arg(short = 'z', requires = "stdin")]
    nul: bool,
    #[arg(num_args = 1..=3, required_unless_present = "stdin", conflicts_with = "stdin")]
    operands: Vec<OsString>,
}

#[derive(Args)]
pub struct ForEachRef {
    #[arg(long)]
    count: Option<usize>,
    #[arg(long, allow_hyphen_values = true)]
    sort: Vec<String>,
    #[arg(long, default_value = "%(objectname) %(objecttype)\t%(refname)")]
    format: String,
    patterns: Vec<OsString>,
}

#[derive(Args)]
pub struct CatFile {
    #[arg(short = 't', group = "object_mode")]
    object_type: bool,
    #[arg(short = 's', group = "object_mode")]
    size: bool,
    #[arg(short = 'p', group = "object_mode")]
    pretty: bool,
    #[arg(long, group = "object_mode")]
    batch: bool,
    #[arg(long, group = "object_mode")]
    batch_check: bool,
    #[arg(long)]
    batch_all_objects: bool,
    #[arg(long, requires = "batch_all_objects")]
    unordered: bool,
    mode_or_object: Option<OsString>,
    object: Option<OsString>,
}

#[derive(Args)]
pub struct Grep {
    #[arg(short = 'n', long)]
    line_number: bool,
    #[arg(short = 'i', long)]
    ignore_case: bool,
    #[arg(short = 'l', long)]
    files_with_matches: bool,
    #[arg(short = 'c', long, conflicts_with = "files_with_matches")]
    count: bool,
    #[arg(short = 'F', long)]
    fixed_strings: bool,
    #[arg(short = 'e', allow_hyphen_values = true)]
    patterns: Vec<OsString>,
    operands: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct Notes {
    #[arg(long = "ref", global = true)]
    reference: Option<OsString>,
    #[command(subcommand)]
    command: Option<NotesCommand>,
}

#[derive(Subcommand)]
enum NotesCommand {
    List {
        object: Option<OsString>,
    },
    Show {
        object: Option<OsString>,
    },
    Add {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(short = 'm', required = true)]
        messages: Vec<OsString>,
        object: Option<OsString>,
    },
    Append {
        #[arg(short = 'm', required = true)]
        messages: Vec<OsString>,
        object: Option<OsString>,
    },
    Remove {
        object: Option<OsString>,
    },
}

pub fn run(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    let Command::Object(command) = command else {
        return Ok(None);
    };
    match command {
        ObjectCommand::HashObject(args) => hash_object(directory, args, out)?,
        ObjectCommand::MkTree(args) => {
            let repo = Repository::discover_scripting(directory)?;
            writeln!(
                out,
                "{}",
                repo.mktree(&stdin_bytes()?, args.nul, args.missing)?
            )?;
        }
        ObjectCommand::CommitTree(args) => {
            let repo = Repository::discover_scripting(directory)?;
            let tree = exact_oid(&repo, os_bytes(&args.tree)?.as_ref(), ObjectKind::Tree)?;
            let parents = bytes(&args.parents)?
                .iter()
                .map(|arg| exact_oid(&repo, arg, ObjectKind::Commit))
                .collect::<Result<Vec<_>>>()?;
            let mut request = integration_request(&repo, &args.messages)?;
            if args.messages.is_empty() {
                request.message = stdin_bytes()?;
            }
            writeln!(out, "{}", repo.commit_tree(tree, &parents, &request)?)?;
        }
        ObjectCommand::CatFile(args) => {
            cat_file(&Repository::discover_scripting(directory)?, args, out)?
        }
        ObjectCommand::ForEachRef(args) => crate::ref_format::run(
            &Repository::discover_scripting(directory)?,
            &args.format,
            &args.sort,
            args.count,
            &bytes(&args.patterns)?,
            out,
        )?,
        ObjectCommand::UpdateRef(args) => {
            update_ref(&Repository::discover_scripting(directory)?, args, out)?
        }
        ObjectCommand::Notes(args) => {
            notes(&Repository::discover_scripting(directory)?, args, out)?
        }
        ObjectCommand::Grep(args) => return grep(directory, args, out).map(Some),
    }
    Ok(Some(0))
}

pub(crate) fn stdin_bytes() -> Result<Vec<u8>> {
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    Ok(input)
}

fn bytes(args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    args.iter().map(|arg| Ok(os_bytes(arg)?.to_vec())).collect()
}

fn exact_oid(repo: &Repository, arg: &[u8], kind: ObjectKind) -> Result<ObjectId> {
    let resolved = repo.resolve(BStr::new(arg))?;
    let object = ObjectReader::new(repo)?.by_id(resolved)?;
    if object.kind != kind {
        return Err(Error::UnexpectedKind {
            expected: kind,
            actual: object.kind,
        }
        .into());
    }
    Ok(resolved)
}

fn hash_object(directory: &Path, args: &HashObject, out: &mut impl Write) -> Result<()> {
    let repo = match Repository::discover_scripting(directory) {
        Ok(repo) => Some(repo),
        Err(Error::Store(error))
            if !args.write
                && matches!(error.as_ref(), rgit_core::store::Error::NotRepository(_)) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    let kind = parse_kind(args.kind.as_bytes())?;
    if args.stdin {
        writeln!(
            out,
            "{}",
            hash_input(repo.as_ref(), kind, &stdin_bytes()?, args.write)?
        )?;
    }
    for name in &args.files {
        writeln!(
            out,
            "{}",
            hash_input(
                repo.as_ref(),
                kind,
                &fs::read(directory.join(name))?,
                args.write
            )?
        )?;
    }
    Ok(())
}

fn cat_file(repo: &Repository, args: &CatFile, out: &mut impl Write) -> Result<()> {
    if args.batch_all_objects && !(args.batch || args.batch_check) {
        return Err("--batch-all-objects requires --batch or --batch-check".into());
    }
    if args.batch || args.batch_check {
        if args.mode_or_object.is_some() || args.object.is_some() {
            return Err("cat-file batch mode takes object names from stdin".into());
        }
        let mut reader = ObjectReader::new(repo)?;
        if args.batch_all_objects {
            for id in repo.all_object_ids(args.unordered)? {
                write_batch_object(&reader.by_id(id)?, args.batch, out)?;
            }
            return Ok(());
        }
        let mut stdin = io::stdin().lock();
        let mut pending = Vec::new();
        let mut chunk = vec![0; 8192];
        loop {
            let count = stdin.read(&mut chunk)?;
            if count == 0 && pending.is_empty() {
                break;
            }
            let start = pending.len();
            pending.extend_from_slice(&chunk[..count]);
            let last = if count == 0 {
                pending.len()
            } else if let Some(last) = chunk[..count].iter().rposition(|&byte| byte == b'\n') {
                start + last
            } else {
                continue;
            };
            let names = pending[..last].split(|&byte| byte == b'\n');
            // A hint over commands already read from stdin. Resolve requests
            // in order so a later miss cannot hide an earlier valid result.
            let _ = reader.prefetch_exact(names.clone());
            for name in names {
                if let Some(object) = reader.get(BStr::new(name))? {
                    write_batch_object(&object, args.batch, out)?;
                } else {
                    out.write_all(name)?;
                    out.write_all(b" missing\n")?;
                }
                out.flush()?;
            }
            if count == 0 {
                break;
            }
            pending.drain(..=last);
        }
        return Ok(());
    }
    let first = os_bytes(
        args.mode_or_object
            .as_deref()
            .ok_or("cat-file requires an object")?,
    )?;
    if args.object_type || args.size || args.pretty {
        if args.object.is_some() {
            return Err("cat-file takes one object with -t, -s or -p".into());
        }
        if args.object_type {
            writeln!(out, "{}", repo.object_info(first)?.kind)?;
        } else if args.size {
            writeln!(out, "{}", repo.object_info(first)?.size)?;
        } else {
            let revision = first;
            let id = repo.resolve(revision)?;
            let object = ObjectReader::new(repo)?.by_id(id)?;
            if object.kind == ObjectKind::Tree {
                for row in object.tree_rows()? {
                    write!(out, "{:06o} {} {}\t", row.mode, row.kind, row.id)?;
                    write_entry_path(out, row.name, false, false)?;
                }
            } else {
                out.write_all(&object.data)?;
            }
        }
    } else {
        let object = os_bytes(
            args.object
                .as_deref()
                .ok_or("cat-file requires a type and object")?,
        )?;
        out.write_all(&repo.object_data(object, parse_kind(first.as_ref())?)?)?;
    }
    Ok(())
}

fn write_batch_object(
    object: &rgit_core::plumbing::Object,
    contents: bool,
    out: &mut impl Write,
) -> Result<()> {
    writeln!(out, "{} {} {}", object.id, object.kind, object.data.len())?;
    if contents {
        out.write_all(&object.data)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn grep(directory: &Path, args: &Grep, out: &mut impl Write) -> Result<u8> {
    let repo = Repository::discover_scripting(directory)?;
    let mut patterns = bytes(&args.patterns)?;
    let revs = if patterns.is_empty() {
        let (pattern, revs) = args
            .operands
            .split_first()
            .ok_or("grep requires a pattern")?;
        patterns.push(os_bytes(pattern)?.to_vec());
        revs
    } else {
        &args.operands
    };
    let patterns: Vec<_> = patterns
        .iter()
        .flat_map(|pattern| pattern.split(|&b| b == b'\n').map(<[u8]>::to_vec))
        .collect();
    let prefix = if repo.work_dir().is_some() {
        worktree_prefix(&repo, directory)?
    } else {
        Vec::new()
    };
    let mut paths = investigation::paths(&repo, directory, &args.paths)?;
    if args.paths.is_empty() && !prefix.is_empty() {
        paths.push(prefix.clone());
    }
    let matches = repo.grep(
        &rgit_core::grep::Query {
            patterns: &patterns,
            fixed: args.fixed_strings,
            ignore_case: args.ignore_case,
            paths: &paths,
            revisions: &bytes(revs)?,
        },
        |matches| {
            let mut name = matches.name;
            if !prefix.is_empty() {
                let begin = if revs.is_empty() {
                    0
                } else {
                    name.iter()
                        .position(|&byte| byte == b':')
                        .map_or(0, |i| i + 1)
                };
                if name[begin..]
                    .strip_prefix(prefix.as_slice())
                    .is_some_and(|rest| rest.starts_with(b"/"))
                {
                    name.drain(begin..begin + prefix.len() + 1);
                }
            }
            if args.files_with_matches {
                out.write_all(&name)?;
                writeln!(out)?;
            } else if args.count {
                out.write_all(&name)?;
                writeln!(out, ":{}", matches.lines.len())?;
            } else {
                for (number, line) in matches.lines {
                    out.write_all(&name)?;
                    if args.line_number {
                        write!(out, ":{number}")?;
                    }
                    out.write_all(b":")?;
                    out.write_all(&line)?;
                    out.write_all(b"\n")?;
                }
            }
            Ok(())
        },
    )?;
    Ok(u8::from(!matches))
}

fn notes(repo: &Repository, args: &Notes, out: &mut impl Write) -> Result<()> {
    let env_ref = std::env::var_os("GIT_NOTES_REF");
    let name = args
        .reference
        .as_deref()
        .or(env_ref.as_deref())
        .map(os_bytes)
        .transpose()?;
    let name = repo.notes_ref(name.map(AsRef::as_ref))?;
    let target = |object: Option<&OsString>| -> Result<ObjectId> {
        Ok(repo.resolve(
            object
                .map(|arg| os_bytes(arg))
                .transpose()?
                .unwrap_or(BStr::new(b"HEAD")),
        )?)
    };
    let message = |messages: &[OsString]| -> Result<Vec<u8>> {
        Ok(stripspace(&bytes(messages)?.join(b"\n\n".as_slice())))
    };
    match &args.command {
        None | Some(NotesCommand::List { object: None }) => {
            for (id, note) in repo.notes_list(&name)? {
                writeln!(out, "{note} {id}")?;
            }
        }
        Some(NotesCommand::List {
            object: Some(object),
        }) => {
            let id = target(Some(object))?;
            let notes = repo.notes_list(&name)?;
            writeln!(out, "{}", notes.get(&id).ok_or("object has no note")?)?;
        }
        Some(NotesCommand::Show { object }) => {
            let id = target(object.as_ref())?;
            let notes = repo.notes_list(&name)?;
            let note =
                ObjectReader::new(repo)?.by_id(*notes.get(&id).ok_or("object has no note")?)?;
            if note.kind != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual: note.kind,
                }
                .into());
            }
            out.write_all(&note.data)?;
        }
        Some(NotesCommand::Add {
            force,
            messages,
            object,
        }) => {
            repo.edit_note(
                &name,
                target(object.as_ref())?,
                NoteEdit::Add {
                    message: &message(messages)?,
                    force: *force,
                },
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Append { messages, object }) => {
            repo.edit_note(
                &name,
                target(object.as_ref())?,
                NoteEdit::Append(&message(messages)?),
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Remove { object }) => {
            repo.edit_note(
                &name,
                target(object.as_ref())?,
                NoteEdit::Remove,
                &integration_request(repo, &[])?,
            )?;
        }
    }
    Ok(())
}

fn update_ref(repo: &Repository, args: &UpdateRef, out: &mut impl Write) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let committer = if repo.config_bytes("user.name").is_none()
        && std::env::var_os("GIT_COMMITTER_NAME").is_none()
    {
        rgit_core::write::Signature {
            name: b"rgit".to_vec(),
            email: b"rgit@localhost".to_vec(),
            seconds: now,
            offset_minutes: 0,
        }
    } else {
        identity(repo, "COMMITTER", now)?
    };
    let log = RefLog {
        committer,
        message: args
            .reason
            .as_deref()
            .map(os_bytes)
            .transpose()?
            .map_or_else(Vec::new, |b| b.to_vec()),
    };
    if args.stdin {
        update_stream(repo, &log, args.nul, io::stdin().lock(), out)
    } else {
        let mut fields = bytes(&args.operands)?;
        if args.delete {
            fields.insert(0, b"delete".to_vec());
        } else {
            fields.insert(0, b"update".to_vec());
        }
        repo.edit_refs(&[ref_edit(repo, &fields, false)?], &log, || Ok(true))?;
        Ok(())
    }
}

fn ref_edit(repo: &Repository, fields: &[Vec<u8>], nul: bool) -> Result<RefEdit> {
    let invalid = || "invalid update-ref command";
    let [verb, name, args @ ..] = fields else {
        return Err(invalid().into());
    };
    let oid = |raw: &[u8]| repo.parse_ref_edit_oid(BStr::new(raw));
    let expect = |raw: Option<&Vec<u8>>| -> Result<RefExpectation> {
        match raw.map(Vec::as_slice) {
            None => Ok(RefExpectation::Any),
            Some(b"") => Ok(RefExpectation::MustNotExist),
            Some(bytes) => {
                let id = oid(bytes)?;
                Ok(if id.is_null() {
                    RefExpectation::MustNotExist
                } else {
                    RefExpectation::MustEqual(id)
                })
            }
        }
    };
    let (action, expected) = match (verb.as_slice(), args) {
        (b"update", [new, old @ ..]) if old.len() <= 1 => {
            let new = if nul && new.is_empty() {
                None
            } else {
                Some(oid(new)?)
            };
            let action = new
                .filter(|id| !id.is_null())
                .map_or(RefAction::Delete, RefAction::Set);
            (action, expect(old.first())?)
        }
        (b"create", [new]) => (RefAction::Set(oid(new)?), RefExpectation::MustNotExist),
        (b"delete", old) if old.len() <= 1 => (RefAction::Delete, expect(old.first())?),
        (b"verify", old) if old.len() <= 1 => (
            RefAction::Verify,
            if old.is_empty() {
                RefExpectation::MustNotExist
            } else {
                expect(old.first())?
            },
        ),
        _ => return Err(invalid().into()),
    };
    Ok(RefEdit {
        name: name.clone(),
        action,
        expected,
    })
}

fn record(input: &mut impl BufRead, nul: bool) -> io::Result<Option<Vec<Vec<u8>>>> {
    let delimiter = if nul { 0 } else { b'\n' };
    let mut line = Vec::new();
    if input.read_until(delimiter, &mut line)? == 0 {
        return Ok(None);
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed update-ref record");
    if line.pop() != Some(delimiter) {
        return Err(invalid());
    }
    if nul {
        let mut parts = line
            .splitn(2, |&byte| byte == b' ')
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        if parts.len() == 2 {
            let number = match parts[0].as_slice() {
                b"update" => 2,
                b"create" | b"delete" | b"verify" => 1,
                _ => return Err(invalid()),
            };
            for _ in 0..number {
                let mut value = Vec::new();
                input.read_until(0, &mut value)?;
                if value.pop() != Some(0) {
                    return Err(invalid());
                }
                parts.push(value);
            }
            if matches!(parts[0].as_slice(), b"update" | b"delete")
                && parts.last().is_some_and(Vec::is_empty)
            {
                parts.pop();
            }
        }
        return Ok(Some(parts));
    }
    let mut parts = Vec::new();
    let mut rest = line.as_slice();
    while !rest.is_empty() {
        if rest.starts_with(b"\"") {
            let (value, tail) = rgit_core::plumbing::quoted_path(rest).map_err(io::Error::other)?;
            parts.push(value);
            if !tail.is_empty() && !tail.starts_with(b" ") {
                return Err(invalid());
            }
            rest = tail;
        } else {
            let end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
            if end == 0 {
                return Err(invalid());
            }
            parts.push(rest[..end].to_vec());
            rest = &rest[end..];
        }
        rest = rest.strip_prefix(b" ").unwrap_or(rest);
    }
    if parts.is_empty() {
        return Err(invalid());
    }
    Ok(Some(parts))
}

fn update_stream(
    repo: &Repository,
    log: &RefLog,
    nul: bool,
    mut input: impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    let mut edits = Vec::new();
    let mut started = false;
    while let Some(fields) = record(&mut input, nul)? {
        let response = match fields.as_slice() {
            [verb] if verb == b"start" && !started && edits.is_empty() => {
                started = true;
                "start: ok"
            }
            [verb] if verb == b"prepare" && started => {
                let mut explicit = true;
                let committed = repo.edit_refs(&edits, log, || {
                    writeln!(out, "prepare: ok")?;
                    out.flush()?;
                    match record(&mut input, nul)?.as_deref() {
                        Some([verb]) if verb == b"commit" => Ok(true),
                        Some([verb]) if verb == b"abort" => Ok(false),
                        None => {
                            explicit = false;
                            Ok(false)
                        }
                        _ => Err(Error::UnsupportedCapability(
                            "prepared transaction requires commit or abort",
                        )),
                    }
                })?;
                edits.clear();
                started = false;
                if !explicit {
                    return Ok(());
                }
                if committed { "commit: ok" } else { "abort: ok" }
            }
            [verb] if verb == b"commit" && started => {
                repo.edit_refs(&edits, log, || Ok(true))?;
                edits.clear();
                started = false;
                "commit: ok"
            }
            [verb] if verb == b"abort" && started => {
                edits.clear();
                started = false;
                "abort: ok"
            }
            _ => {
                edits.push(ref_edit(repo, &fields, nul)?);
                continue;
            }
        };
        writeln!(out, "{response}")?;
        out.flush()?;
    }
    if !started && !edits.is_empty() {
        repo.edit_refs(&edits, log, || Ok(true))?;
    }
    Ok(())
}
