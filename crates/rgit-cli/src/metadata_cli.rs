use std::{
    ffi::OsString,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::Args;
use rgit_core::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    mailmap::{Contact, Mailmap},
    name_rev::{NameRevOptions, RevisionNamer},
    rev_list::RevListOptions,
    store::{
        self,
        config_stack::{self, Setting},
    },
    trailers,
};

use crate::{Result, os_bytes};

#[derive(Args)]
pub struct CheckMailmap {
    #[arg(long)]
    stdin: bool,
    contacts: Vec<OsString>,
}

pub(crate) fn report_mailmap_link(map: &Mailmap) {
    if map.skipped_symlink() {
        diagnostic!("error: unable to open mailmap at .mailmap: Too many levels of symbolic links");
    }
}

pub fn check_mailmap(
    args: &CheckMailmap,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    if !args.stdin && args.contacts.is_empty() {
        return Err("check-mailmap requires contacts or --stdin".into());
    }
    let repo = Repository::discover_history(directory)?;
    let map = Mailmap::from_config(&repo, directory, overrides, None, None)?;
    report_mailmap_link(&map);
    let mut emit = |input: &[u8]| -> Result<()> {
        out.write_all(&map.resolve(Contact::from_argument(input)).display(true))?;
        writeln!(out)?;
        Ok(())
    };
    for contact in &args.contacts {
        emit(os_bytes(contact)?.as_ref())?;
    }
    if args.stdin {
        let mut stdin = crate::runner::stdin();
        let mut line = Vec::new();
        while read_line(&mut stdin, &mut line)? {
            emit(line.strip_suffix(b"\n").unwrap_or(&line))?;
        }
    }
    Ok(0)
}

fn read_line(input: &mut impl BufRead, buffer: &mut Vec<u8>) -> Result<bool> {
    buffer.clear();
    input
        .take((trailers::INPUT_LIMIT + 1) as u64)
        .read_until(b'\n', buffer)?;
    if buffer.len() > trailers::INPUT_LIMIT {
        return Err("input line exceeds the read limit".into());
    }
    Ok(!buffer.is_empty())
}

#[derive(Args)]
pub struct NameRev {
    #[arg(long)]
    tags: bool,
    #[arg(long = "refs")]
    patterns: Vec<OsString>,
    #[arg(long)]
    exclude: Vec<OsString>,
    #[arg(long)]
    name_only: bool,
    #[arg(long = "always")]
    _always: bool,
    #[arg(long, conflicts_with_all = ["stdin", "annotate_stdin", "revisions"])]
    all: bool,
    #[arg(long, conflicts_with = "revisions")]
    stdin: bool,
    #[arg(long, conflicts_with = "revisions")]
    annotate_stdin: bool,
    revisions: Vec<OsString>,
}

pub fn name_rev(
    args: &NameRev,
    directory: &Path,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let repo = Repository::discover_history(directory)?;
    let options = NameRevOptions {
        tags: args.tags,
        name_only: args.name_only,
        patterns: &bytes(&args.patterns)?,
        exclude: &bytes(&args.exclude)?,
    };
    let mut resolved = Vec::new();
    for revision in bytes(&args.revisions)? {
        match repo.resolve(revision) {
            Ok(id) => resolved.push((revision, id)),
            Err(Error::Store(error)) if matches!(*error, store::Error::MissingRef(_)) => {
                writeln!(err, "Could not get sha1 for {revision}. Skipping.")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    if args.stdin || args.annotate_stdin {
        if args.stdin {
            writeln!(
                err,
                "warning: --stdin is deprecated. Please use --annotate-stdin instead, which is functionally equivalent.\nThis option will be removed in a future release."
            )?;
        }
        let mut names = repo.revision_namer(&options)?;
        let mut input = crate::runner::stdin();
        let mut line = Vec::new();
        let len = repo.object_hash().byte_len() * 2;
        while read_line(&mut input, &mut line)? {
            annotate(out, &line, &mut names, len, args.name_only)?;
            if !line.ends_with(b"\n") {
                writeln!(out)?;
            }
        }
        return Ok(0);
    }
    let targets: Vec<_> = resolved.iter().map(|&(_, id)| id).collect();
    let names = repo.revision_names_for(&options, &targets)?;
    let mut emit = |label: &[u8], id: ObjectId| -> Result<()> {
        if !args.name_only {
            out.write_all(label)?;
            out.write_all(b" ")?;
        }
        if let Some(name) = names.name(id) {
            out.write_all(&name)?;
        } else {
            out.write_all(b"undefined")?;
        }
        writeln!(out)?;
        Ok(())
    };
    if args.all {
        let list = repo.rev_list(
            &[],
            &RevListOptions {
                all: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        for row in list.commits {
            emit(row.id.to_string().as_bytes(), row.id)?;
        }
    } else {
        for (revision, id) in resolved {
            emit(revision.as_ref(), id)?;
        }
    }
    Ok(0)
}

fn annotate(
    out: &mut impl Write,
    line: &[u8],
    names: &mut RevisionNamer,
    len: usize,
    name_only: bool,
) -> Result<()> {
    let hex = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
    for word in line.chunk_by(|left, right| hex(left) == hex(right)) {
        if word.len() == len
            && hex(&word[0])
            && let Some(name) = names.name(ObjectId::from_hex(word)?)?
        {
            if name_only {
                out.write_all(&name)?;
            } else {
                out.write_all(word)?;
                out.write_all(b" (")?;
                out.write_all(&name)?;
                out.write_all(b")")?;
            }
        } else {
            out.write_all(word)?;
        }
    }
    Ok(())
}

pub fn bytes(values: &[OsString]) -> Result<Vec<&BStr>> {
    values.iter().map(|arg| os_bytes(arg)).collect()
}

pub fn optional_repo(directory: &Path) -> Result<Option<Repository>> {
    match Repository::discover_history(directory) {
        Ok(repo) => Ok(Some(repo)),
        Err(Error::Store(error)) if matches!(*error, store::Error::NotRepository(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn interpret_trailers(
    args: &[OsString],
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let mut options = trailers::Options::default();
    let mut rule = trailers::Rule::default();
    let mut in_place = false;
    let mut end_options = false;
    let mut files = Vec::<PathBuf>::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let raw: &[u8] = os_bytes(arg)?.as_ref();
        if end_options || !raw.starts_with(b"-") || raw == b"-" {
            files.push(directory.join(arg));
            continue;
        }
        let (key, inline) = raw
            .iter()
            .position(|&byte| byte == b'=')
            .map_or((raw, None), |index| {
                (&raw[..index], Some(&raw[index + 1..]))
            });
        let mut value = || -> Result<&[u8]> {
            if let Some(value) = inline {
                return Ok(value);
            }
            Ok(os_bytes(args.next().ok_or("missing trailer option value")?)?.as_ref())
        };
        match key {
            b"--" => end_options = true,
            b"--parse" => {
                options.only_input = true;
                options.only_trailers = true;
                options.unfold = true;
            }
            b"--only-input" | b"--no-only-input" => options.only_input = key == b"--only-input",
            b"--only-trailers" | b"--no-only-trailers" => {
                options.only_trailers = key == b"--only-trailers"
            }
            b"--unfold" | b"--no-unfold" => options.unfold = key == b"--unfold",
            b"--in-place" => in_place = true,
            b"--trailer" => options.additions.push(trailers::Addition {
                input: value()?.to_vec(),
                rule,
            }),
            b"--where" => {
                rule.position = Some(trailers::Where::parse(value()?).ok_or("invalid --where")?)
            }
            b"--if-exists" => {
                rule.exists = Some(trailers::Exists::parse(value()?).ok_or("invalid --if-exists")?)
            }
            b"--if-missing" => {
                rule.add_missing =
                    Some(trailers::parse_missing(value()?).ok_or("invalid --if-missing")?)
            }
            b"--no-where" => rule.position = None,
            b"--no-if-exists" => rule.exists = None,
            b"--no-if-missing" => rule.add_missing = None,
            _ => return Err(format!("unknown trailer option {}", raw.escape_ascii()).into()),
        }
    }
    if in_place && files.is_empty() {
        return Err("interpret-trailers --in-place requires a file".into());
    }
    let repo = optional_repo(directory)?;
    let config = trailers::Config::load(repo.as_ref(), directory, overrides)?;
    if files.is_empty() {
        let mut input = Vec::new();
        crate::runner::stdin()
            .take((trailers::INPUT_LIMIT + 1) as u64)
            .read_to_end(&mut input)?;
        if input.len() > trailers::INPUT_LIMIT {
            return Err("trailer input exceeds the read limit".into());
        }
        out.write_all(&trailers::interpret(&input, &options, &config)?)?;
    } else {
        for file in files {
            out.write_all(&trailers::interpret_file(
                &file, &options, &config, in_place,
            )?)?;
        }
    }
    Ok(0)
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("var_target").required(true).multiple(false).args(["list", "variable"])))]
pub struct Var {
    #[arg(short = 'l')]
    list: bool,
    #[command(flatten)]
    nul: crate::shared_args::NulArg,
    variable: Option<String>,
}

const VARIABLES: [&str; 6] = [
    "GIT_COMMITTER_IDENT",
    "GIT_AUTHOR_IDENT",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_DEFAULT_BRANCH",
];

pub fn var(
    args: &Var,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let repo = optional_repo(directory)?;
    let settings = match &repo {
        Some(repo) => repo.config_stack(directory, None, true, overrides)?,
        None => config_stack::load(directory, None, None, true, overrides)?,
    };
    let now: i64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let end = if args.nul.nul {
        b"\0".as_slice()
    } else {
        b"\n"
    };
    if args.list {
        for setting in &settings {
            let entry = &setting.entry;
            out.write_all(entry.section.as_ref())?;
            out.write_all(b".")?;
            if let Some(subsection) = &entry.subsection {
                out.write_all(subsection)?;
                out.write_all(b".")?;
            }
            out.write_all(&entry.name)?;
            if let Some(value) = &entry.value {
                out.write_all(b"=")?;
                out.write_all(value)?;
            }
            out.write_all(end)?;
        }
        for variable in VARIABLES {
            if let Some(value) = var_value(variable, &settings, now, false)? {
                write!(out, "{variable}=")?;
                out.write_all(&value)?;
                out.write_all(end)?;
            }
        }
        return Ok(0);
    }
    if let Some(name) = args.variable.as_deref() {
        let disabled = |key| {
            environment(key).is_some_and(|v| {
                !matches!(
                    v.to_ascii_lowercase().as_slice(),
                    b"" | b"false" | b"off" | b"no" | b"0"
                )
            })
        };
        let paths = match name {
            "GIT_CONFIG_GLOBAL" => config_stack::global_paths(),
            "GIT_CONFIG_SYSTEM" if !disabled("GIT_CONFIG_NOSYSTEM") => {
                vec![config_stack::system_path()]
            }
            "GIT_ATTR_SYSTEM" if !disabled("GIT_ATTR_NOSYSTEM") => {
                vec![PathBuf::from("/etc/gitattributes")]
            }
            "GIT_ATTR_GLOBAL" => {
                if let Some(value) = config(&settings, b"core.attributesfile") {
                    vec![config_stack::interpolate_path(
                        &value,
                        config_stack::home().as_deref(),
                    )?]
                } else {
                    rgit_core::environment::var_os("XDG_CONFIG_HOME")
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .or_else(|| config_stack::home().map(|home| home.join(".config")))
                        .map(|dir| dir.join("git/attributes"))
                        .into_iter()
                        .collect()
                }
            }
            "GIT_SHELL_PATH" => vec![PathBuf::from("/bin/sh")],
            "GIT_CONFIG_SYSTEM" | "GIT_ATTR_SYSTEM" => return Ok(1),
            name if VARIABLES.contains(&name) => Vec::new(),
            _ => {
                diagnostic!("usage: rgit var (-l | <variable>)");
                return Ok(129);
            }
        };
        if !paths.is_empty() {
            for path in paths {
                out.write_all(&crate::git_path_bytes(&path)?)?;
                out.write_all(end)?;
            }
            return Ok(0);
        }
    }
    if let Some(value) = var_value(
        args.variable.as_deref().unwrap_or_default(),
        &settings,
        now,
        true,
    )? {
        out.write_all(&value)?;
        out.write_all(end)?;
        return Ok(0);
    }
    Ok(1)
}

fn config(settings: &[Setting], key: &[u8]) -> Option<Vec<u8>> {
    settings
        .iter()
        .rev()
        .find(|setting| config_stack::matches_key(&setting.entry, key).unwrap_or(false))
        .map(|setting| setting.entry.value.clone().unwrap_or_default())
}

fn environment(key: &str) -> Option<Vec<u8>> {
    rgit_core::environment::var_os(key).map(|value| value.into_encoded_bytes())
}

fn editor(settings: &[Setting]) -> Option<Vec<u8>> {
    let dumb = rgit_core::environment::var_os("TERM").is_none_or(|term| term == "dumb");
    environment("GIT_EDITOR")
        .or_else(|| config(settings, b"core.editor"))
        .or_else(|| (!dumb).then(|| environment("VISUAL")).flatten())
        .or_else(|| environment("EDITOR"))
        .or_else(|| (!dumb).then(|| b"vi".to_vec()))
}

fn var_value(
    variable: &str,
    settings: &[Setting],
    now: i64,
    strict: bool,
) -> Result<Option<Vec<u8>>> {
    let value = match variable {
        "GIT_EDITOR" => editor(settings),
        "GIT_SEQUENCE_EDITOR" => environment("GIT_SEQUENCE_EDITOR")
            .or_else(|| config(settings, b"sequence.editor"))
            .or_else(|| editor(settings)),
        "GIT_PAGER" => Some(
            environment("GIT_PAGER")
                .or_else(|| config(settings, b"core.pager"))
                .or_else(|| environment("PAGER"))
                .map_or_else(
                    || b"less".to_vec(),
                    |value| {
                        if value.is_empty() {
                            b"cat".to_vec()
                        } else {
                            value
                        }
                    },
                ),
        ),
        "GIT_DEFAULT_BRANCH" => Some(default_branch(settings)),
        "GIT_AUTHOR_IDENT" | "GIT_COMMITTER_IDENT" => {
            let role = if variable == "GIT_AUTHOR_IDENT" {
                "AUTHOR"
            } else {
                "COMMITTER"
            };
            let lookup = |field: &str| {
                environment(&format!("GIT_{role}_{}", field.to_ascii_uppercase()))
                    .or_else(|| {
                        config(
                            settings,
                            format!("{}.{field}", role.to_ascii_lowercase()).as_bytes(),
                        )
                    })
                    .or_else(|| config(settings, format!("user.{field}").as_bytes()))
            };
            let name = lookup("name");
            let email = lookup("email").or_else(|| environment("EMAIL"));
            let identity = match crate::identity_from_values(role, now, name, email) {
                Ok(identity) => identity,
                Err(_) if !strict => return Ok(None),
                Err(error) => return Err(error),
            };
            let zone = identity.offset_minutes.unsigned_abs();
            let sign = if identity.offset_minutes < 0 {
                '-'
            } else {
                '+'
            };
            let suffix = format!(
                "> {} {sign}{:02}{:02}",
                identity.seconds,
                zone / 60,
                zone % 60
            );
            Some(
                [
                    identity.name.as_slice(),
                    b" <",
                    &identity.email,
                    suffix.as_bytes(),
                ]
                .concat(),
            )
        }
        _ => return Ok(None),
    };
    Ok(value)
}

pub(super) fn default_branch(settings: &[Setting]) -> Vec<u8> {
    environment("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME")
        .or_else(|| config(settings, b"init.defaultbranch"))
        .unwrap_or_else(|| b"master".to_vec())
}
