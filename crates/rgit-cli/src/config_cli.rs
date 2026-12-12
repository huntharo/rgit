//! `rgit config`: scoped reads, typed values, pattern and URL queries, and
//! single-key edits.

use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{ArgGroup, Args};
use rgit_core::{
    Repository,
    store::{
        config_query::{self, Context, Pattern, UrlParts, ValueType},
        config_stack::{self, Scope, Setting},
    },
    write::LocalRepository,
};

use crate::{Result, os_bytes};

#[derive(Args)]
#[command(group(ArgGroup::new("config_action").args(["get", "get_all", "get_regexp", "get_urlmatch", "list", "unset", "unset_all"])))]
#[command(group(ArgGroup::new("config_type").args(["value_type", "type_bool", "type_int", "type_bool_or_int", "type_path", "type_expiry_date"])))]
pub struct Config {
    #[arg(long)]
    local: bool,
    #[arg(long, conflicts_with_all = ["local", "worktree", "system"])]
    global: bool,
    #[arg(long, conflicts_with_all = ["local", "worktree"])]
    system: bool,
    #[arg(long, conflicts_with = "local")]
    worktree: bool,
    /// Use the given config file instead of the repository hierarchy.
    #[arg(short = 'f', long, value_name = "FILE", conflicts_with_all = ["local", "global", "system", "worktree"])]
    file: Option<PathBuf>,
    /// Read config from the given blob object.
    #[arg(long, value_name = "BLOB", conflicts_with_all = ["local", "global", "system", "worktree", "file"])]
    blob: Option<OsString>,
    #[arg(long, overrides_with = "no_includes")]
    includes: bool,
    #[arg(long, overrides_with = "includes")]
    no_includes: bool,
    #[arg(long)]
    show_origin: bool,
    #[arg(long)]
    show_scope: bool,
    #[arg(long)]
    get: bool,
    #[arg(long)]
    get_all: bool,
    #[arg(long)]
    get_regexp: bool,
    #[arg(long)]
    get_urlmatch: bool,
    #[arg(short = 'l', long)]
    list: bool,
    #[arg(long)]
    unset: bool,
    #[arg(long)]
    unset_all: bool,
    #[arg(long)]
    name_only: bool,
    /// Terminate values with NUL and separate keys from values with a newline.
    #[arg(short = 'z', long = "null")]
    null: bool,
    #[arg(long = "type", value_name = "TYPE")]
    value_type: Option<String>,
    #[arg(long = "bool")]
    type_bool: bool,
    #[arg(long = "int")]
    type_int: bool,
    #[arg(long = "bool-or-int")]
    type_bool_or_int: bool,
    #[arg(long = "path")]
    type_path: bool,
    #[arg(long = "expiry-date")]
    type_expiry_date: bool,
    /// Print this value when a --get finds no entry.
    #[arg(long, value_name = "VALUE")]
    default: Option<OsString>,
    key: Option<OsString>,
    value: Option<OsString>,
}

fn usage(message: &str) -> Result<u8> {
    eprintln!("error: {message}");
    Ok(129)
}

impl Config {
    fn value_type(&self) -> Result<Option<ValueType>> {
        Ok(Some(if let Some(name) = &self.value_type {
            ValueType::parse(name).ok_or_else(|| format!("unrecognized --type argument, {name}"))?
        } else if self.type_bool {
            ValueType::Bool
        } else if self.type_int {
            ValueType::Int
        } else if self.type_bool_or_int {
            ValueType::BoolOrInt
        } else if self.type_path {
            ValueType::Path
        } else if self.type_expiry_date {
            ValueType::ExpiryDate
        } else {
            return Ok(None);
        }))
    }

    fn scope(&self) -> Option<Scope> {
        if self.system {
            Some(Scope::System)
        } else if self.global {
            Some(Scope::Global)
        } else if self.local {
            Some(Scope::Local)
        } else if self.worktree {
            Some(Scope::Worktree)
        } else {
            None
        }
    }

    fn reads(&self) -> bool {
        self.list || self.get || self.get_all || self.get_regexp || self.get_urlmatch
    }

    /// `config <key>` without a value or action reads the key.
    fn implicit_get(&self) -> bool {
        !self.reads() && !self.unset && !self.unset_all && self.value.is_none()
    }
}

struct Printer<'a> {
    args: &'a Config,
    directory: &'a Path,
    repo: Option<&'a Repository>,
    scope: Option<Scope>,
    kind: Option<ValueType>,
    context: Context<'a>,
}

impl Printer<'_> {
    fn separator(&self) -> u8 {
        if self.args.null { 0 } else { b'\t' }
    }

    fn terminator(&self) -> u8 {
        if self.args.null { 0 } else { b'\n' }
    }

    fn prefix(&self, out: &mut impl Write, setting: &Setting) -> Result<()> {
        if self.args.show_scope {
            let reported = if self.scope == Some(Scope::Worktree) {
                Scope::Local
            } else {
                setting.scope
            };
            out.write_all(reported.name().as_bytes())?;
            out.write_all(&[self.separator()])?;
        }
        if self.args.show_origin {
            let label = self.origin(setting)?;
            if self.args.null || label == b"command line:" {
                out.write_all(&label)?;
            } else {
                crate::write_config_origin(out, &label)?;
            }
            out.write_all(&[self.separator()])?;
        }
        Ok(())
    }

    fn origin(&self, setting: &Setting) -> Result<Vec<u8>> {
        let Some(path) = &setting.origin else {
            if let Some(blob) = &self.args.blob {
                return Ok([b"blob:".as_slice(), os_bytes(blob)?.as_ref()].concat());
            }
            return Ok(b"command line:".to_vec());
        };
        if let Some(file) = &self.args.file
            && *path == self.directory.join(file)
        {
            return Ok([b"file:".as_slice(), os_bytes(file.as_os_str())?.as_ref()].concat());
        }
        let root = self
            .repo
            .and_then(Repository::work_dir)
            .unwrap_or(self.directory);
        let path = if matches!(setting.scope, Scope::Local | Scope::Worktree) {
            path.strip_prefix(root).unwrap_or(path)
        } else {
            path
        };
        // Report Git's `/` separators, including for include paths that
        // were joined natively on Windows.
        Ok([b"file:".as_slice(), &crate::git_path_bytes(path)?].concat())
    }

    fn value(&self, key: &[u8], value: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
        match self.kind {
            Some(kind) => Ok(Some(config_query::canonical(
                kind,
                key,
                value,
                &self.context,
            )?)),
            None => Ok(value.map(<[u8]>::to_vec)),
        }
    }

    /// `key=value` for `--list`; `key value` for the pattern queries.
    fn pair(
        &self,
        out: &mut impl Write,
        key: &[u8],
        value: Option<&[u8]>,
        delimiter: u8,
    ) -> Result<()> {
        out.write_all(key)?;
        if !self.args.name_only
            && let Some(value) = value
        {
            out.write_all(&[if self.args.null { b'\n' } else { delimiter }])?;
            out.write_all(value)?;
        }
        out.write_all(&[self.terminator()])?;
        Ok(())
    }
}

pub(crate) fn run<W: Write>(
    args: &Config,
    directory: &Path,
    overrides: &[OsString],
    out: &mut W,
) -> Result<u8> {
    let kind = args.value_type()?;
    let get = args.get || args.implicit_get();
    if args.default.is_some() && !get {
        return usage("--default is only applicable to --get");
    }
    if args.name_only && !(args.list || args.get_regexp) {
        return usage("--name-only is only applicable to --list or --get-regexp");
    }
    if (args.show_origin || args.show_scope) && !args.reads() && !get {
        return usage("--show-origin and --show-scope are only applicable to reads");
    }
    if (args.show_origin || args.show_scope) && args.get_urlmatch {
        return usage(
            "--show-origin is only applicable to --get, --get-all, --get-regexp, and --list",
        );
    }
    let scope = args.scope();
    let repo = crate::external_git::discover(directory)?;
    let home = config_stack::home();
    let printer = Printer {
        args,
        directory,
        repo: repo.as_ref(),
        scope,
        kind,
        context: Context {
            home: home.as_deref(),
            now: now()?,
        },
    };
    let value_pattern = match args
        .value
        .as_ref()
        .filter(|_| args.get || args.get_all || args.get_regexp || args.unset || args.unset_all)
    {
        Some(raw) => match Pattern::value(os_bytes(raw)?.as_ref()) {
            Ok(pattern) => Some(pattern),
            Err(error) => {
                eprintln!("error: {error}");
                return Ok(6);
            }
        },
        None => None,
    };
    if !args.reads() && !get {
        return write(
            args,
            &printer,
            directory,
            repo.as_ref(),
            value_pattern.as_ref(),
        );
    }
    let explicit = scope.is_some() || args.file.is_some() || args.blob.is_some();
    let includes = args.includes || (!explicit && !args.no_includes);
    let mut settings = if let Some(file) = &args.file {
        match &repo {
            Some(repo) => repo.config_file_settings(&directory.join(file), includes)?,
            None => config_stack::load_file(&directory.join(file), None, includes)?,
        }
    } else if let Some(blob) = &args.blob {
        repo.as_ref()
            .ok_or("config --blob requires a repository")?
            .config_blob_settings(os_bytes(blob)?, includes)?
    } else {
        match &repo {
            Some(repo) => repo.config_stack(directory, scope, includes, overrides)?,
            None => config_stack::load(directory, None, scope, includes, overrides)?,
        }
    };
    if args.list {
        if args.key.is_some() || args.value.is_some() {
            return Err("config --list accepts no key".into());
        }
        for setting in &settings {
            printer.prefix(out, setting)?;
            let key = config_query::canonical_key(&setting.entry);
            printer.pair(out, &key, setting.entry.value.as_deref(), b'=')?;
        }
        return Ok(0);
    }
    let key: &[u8] = os_bytes(args.key.as_ref().ok_or("config requires a key")?)?.as_ref();
    if args.get_urlmatch {
        let url = args
            .value
            .as_ref()
            .ok_or("config --get-urlmatch requires a URL")?;
        let url = UrlParts::parse(os_bytes(url)?.as_ref())?;
        let (section, name) = match key.iter().position(|&b| b == b'.') {
            Some(dot) => (&key[..dot], Some(&key[dot + 1..])),
            None => (key, None),
        };
        if name.is_some_and(|name| name.contains(&b'.') || name.is_empty()) || section.is_empty() {
            return Err("config --get-urlmatch requires <section>[.<key>]".into());
        }
        let found = config_query::url_matches(&settings, section, name, &url);
        if found.is_empty() {
            return Ok(1);
        }
        for (full, setting) in found {
            let value = printer.value(&full, setting.entry.value.as_deref())?;
            if name.is_some() {
                out.write_all(value.as_deref().unwrap_or_default())?;
                out.write_all(&[printer.terminator()])?;
            } else {
                printer.pair(out, &full, value.as_deref(), b' ')?;
            }
        }
        return Ok(0);
    }
    if args.get_regexp {
        let pattern = match Pattern::key(key) {
            Ok(pattern) => pattern,
            Err(error) => {
                eprintln!("error: {error}");
                return Ok(6);
            }
        };
        let mut found = false;
        for setting in &settings {
            let full = config_query::canonical_key(&setting.entry);
            if !pattern.matches(&full)? {
                continue;
            }
            if let Some(values) = &value_pattern
                && !values.matches_value(setting.entry.value.as_deref())?
            {
                continue;
            }
            found = true;
            printer.prefix(out, setting)?;
            let value = if args.name_only {
                None
            } else {
                printer.value(&full, setting.entry.value.as_deref())?
            };
            printer.pair(out, &full, value.as_deref(), b' ')?;
        }
        return Ok(if found { 0 } else { 1 });
    }
    config_stack::validate_key(key)?;
    let mut kept = Vec::new();
    for setting in settings.drain(..) {
        if config_stack::matches_key(&setting.entry, key)?
            && value_pattern.as_ref().map_or(Ok(true), |p| {
                p.matches_value(setting.entry.value.as_deref())
            })?
        {
            kept.push(setting);
        }
    }
    if kept.is_empty() {
        if let Some(default) = &args.default {
            let value = printer
                .value(key, Some(os_bytes(default)?.as_ref()))?
                .unwrap_or_default();
            out.write_all(&value)?;
            out.write_all(&[printer.terminator()])?;
            return Ok(0);
        }
        return Ok(1);
    }
    let start = if get { kept.len() - 1 } else { 0 };
    for setting in &kept[start..] {
        printer.prefix(out, setting)?;
        let value = printer.value(key, setting.entry.value.as_deref())?;
        out.write_all(value.as_deref().unwrap_or_default())?;
        out.write_all(&[printer.terminator()])?;
    }
    Ok(0)
}

fn write(
    args: &Config,
    printer: &Printer<'_>,
    directory: &Path,
    repo: Option<&Repository>,
    pattern: Option<&Pattern>,
) -> Result<u8> {
    if args.blob.is_some() {
        return Err("writing config blobs is not supported".into());
    }
    let key: &[u8] = os_bytes(args.key.as_ref().ok_or("config requires a key")?)?.as_ref();
    let value = if args.unset || args.unset_all {
        None
    } else {
        let raw = os_bytes(
            args.value
                .as_ref()
                .ok_or("setting config requires a value")?,
        )?;
        Some(match printer.kind {
            Some(kind) => {
                config_query::normalize_for_write(kind, key, raw.as_ref(), &printer.context)?
            }
            None => raw.to_vec(),
        })
    };
    let value = value.as_deref();
    let changed = if let Some(file) = &args.file {
        rgit_core::write::config_file_change_matching(
            &directory.join(file),
            key,
            value,
            args.unset_all,
            pattern,
        )?
    } else {
        match printer.scope {
            Some(scope @ (Scope::Global | Scope::System)) => {
                rgit_core::write::config_file_change_matching(
                    &config_stack::write_path(directory, scope)?,
                    key,
                    value,
                    args.unset_all,
                    pattern,
                )?
            }
            Some(Scope::Worktree) => repo
                .ok_or("worktree config requires a repository")?
                .worktree_config_change_matching(key, value, args.unset_all, pattern)?,
            _ => {
                let local = LocalRepository::discover_tags(directory)?;
                if let Some(value) = value {
                    local.config_set(key, value)?
                } else {
                    local.config_unset_matching(key, args.unset_all, pattern)?
                }
            }
        }
    };
    Ok(if !changed && value.is_none() { 5 } else { 0 })
}

fn now() -> Result<i64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}
