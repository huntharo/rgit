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
    write::{ConfigEdit, ConfigMatch, LocalRepository},
};

use crate::{Result, os_bytes};

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
#[command(group(ArgGroup::new("config_action").args(["get", "get_all", "get_regexp", "get_urlmatch", "list", "unset", "unset_all", "remove_section", "replace_all", "rename_section"])))]
#[command(group(ArgGroup::new("config_type").args(["value_type", "type_bool", "type_int", "type_bool_or_int", "type_path", "type_expiry_date"])))]
pub struct Config {
    #[command(flatten)]
    source: ConfigSource,
    #[command(flatten)]
    action: ConfigAction,
    #[command(flatten)]
    query: ConfigQuery,
    #[command(flatten)]
    typing: ConfigType,
    #[command(flatten)]
    edits: ConfigEdits,
}

#[derive(Args)]
#[group(skip)]
struct ConfigEdits {
    #[arg(long)]
    replace_all: bool,
    #[arg(long)]
    rename_section: bool,
    #[arg(long, requires = "replace_all")]
    fixed_value: bool,
    #[arg(requires = "replace_all", value_name = "VALUE-PATTERN")]
    replace_pattern: Option<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct ConfigSource {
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
}

#[derive(Args)]
#[group(skip)]
struct ConfigAction {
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
    #[arg(long, alias = "append", conflicts_with = "config_action")]
    add: bool,
    #[arg(long, hide = true)]
    command_form: bool,
    #[arg(long, conflicts_with = "add")]
    all: bool,
}

#[derive(Args)]
#[group(skip)]
struct ConfigQuery {
    #[arg(long, requires = "get")]
    regexp: bool,
    #[arg(long, requires = "get")]
    show_names: bool,
    #[arg(long, requires = "get")]
    url: Option<OsString>,
    #[arg(long = "value", value_name = "PATTERN", conflicts_with = "add")]
    value_pattern: Option<OsString>,
    #[arg(long)]
    unset: bool,
    #[arg(long)]
    unset_all: bool,
    #[arg(long, conflicts_with_all=["value","add","worktree"])]
    remove_section: bool,
    #[arg(long)]
    name_only: bool,
    /// Terminate values with NUL and separate keys from values with a newline.
    #[arg(short = 'z', long = "null")]
    null: bool,
}

#[derive(Args)]
#[group(skip)]
struct ConfigType {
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
    diagnostic!("error: {message}");
    Ok(129)
}

impl Config {
    /// Explicit sources only need checkout context for conditional includes.
    pub(crate) fn standalone(&self) -> bool {
        !self.source.includes
            && (self.source.global || self.source.system || self.source.file.is_some())
    }

    fn value_type(&self) -> Result<Option<ValueType>> {
        Ok(Some(if let Some(name) = &self.typing.value_type {
            ValueType::parse(name).ok_or_else(|| format!("unrecognized --type argument, {name}"))?
        } else if self.typing.type_bool {
            ValueType::Bool
        } else if self.typing.type_int {
            ValueType::Int
        } else if self.typing.type_bool_or_int {
            ValueType::BoolOrInt
        } else if self.typing.type_path {
            ValueType::Path
        } else if self.typing.type_expiry_date {
            ValueType::ExpiryDate
        } else {
            return Ok(None);
        }))
    }

    fn scope(&self) -> Option<Scope> {
        if self.source.system {
            Some(Scope::System)
        } else if self.source.global {
            Some(Scope::Global)
        } else if self.source.local {
            Some(Scope::Local)
        } else if self.source.worktree {
            Some(Scope::Worktree)
        } else {
            None
        }
    }

    fn reads(&self) -> bool {
        self.action.list
            || self.action.get
            || self.action.get_all
            || self.action.get_regexp
            || self.action.get_urlmatch
    }

    /// `config <key>` without a value or action reads the key.
    fn implicit_get(&self) -> bool {
        !self.action.command_form
            && !self.reads()
            && !self.action.add
            && !self.query.unset
            && !self.edits.replace_all
            && !self.edits.rename_section
            && !self.query.remove_section
            && !self.query.unset_all
            && self.typing.value.is_none()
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
        if self.args.query.null { 0 } else { b'\t' }
    }

    fn terminator(&self) -> u8 {
        if self.args.query.null { 0 } else { b'\n' }
    }

    fn prefix(&self, out: &mut impl Write, setting: &Setting) -> Result<()> {
        if self.args.source.show_scope {
            let reported = if self.scope == Some(Scope::Worktree) {
                Scope::Local
            } else {
                setting.scope
            };
            out.write_all(reported.name().as_bytes())?;
            out.write_all(&[self.separator()])?;
        }
        if self.args.source.show_origin {
            let label = self.origin(setting)?;
            if self.args.query.null || label == b"command line:" {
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
            if let Some(blob) = &self.args.source.blob {
                return Ok([b"blob:".as_slice(), os_bytes(blob)?.as_ref()].concat());
            }
            return Ok(b"command line:".to_vec());
        };
        if let Some(file) = &self.args.source.file
            && *path == self.directory.join(file)
        {
            return Ok([b"file:".as_slice(), os_bytes(file.as_os_str())?.as_ref()].concat());
        }
        if let Some(repo) = self.repo
            && let Some(explicit) = rgit_core::store::discover::Selection::explicit_git_dir()
            && let Ok(suffix) = path.strip_prefix(repo.git_dir())
            && repo
                .work_dir()
                .is_none_or(|root| root == self.directory || !self.directory.starts_with(root))
        {
            let base = rgit_core::store::discover::resolve_git_dir(self.directory, &explicit)?;
            return Ok([
                b"file:".as_slice(),
                &crate::git_path_bytes(&base.join(suffix))?,
            ]
            .concat());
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
        if !self.args.query.name_only
            && let Some(value) = value
        {
            out.write_all(&[if self.args.query.null {
                b'\n'
            } else {
                delimiter
            }])?;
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
    if args.action.command_form && (args.edits.replace_all || args.edits.rename_section) {
        return usage("legacy config edits cannot be used with a subcommand");
    }
    if args.action.list == args.typing.key.is_some() {
        return usage("wrong number of config arguments");
    }
    if args.action.command_form
        && (args.action.get || args.query.unset)
        && args.typing.value.is_some()
    {
        return usage("use --value=<pattern> to filter values");
    }
    if args.query.url.is_some()
        && (args.query.regexp || args.action.all || args.query.value_pattern.is_some())
    {
        return Err("--url is incompatible with --regexp, --all or --value".into());
    }
    if args.typing.default.is_some() && (args.action.all || args.query.url.is_some()) {
        return Err("--default cannot be used with --all or --url".into());
    }
    if !args.action.command_form
        && (args.action.all || args.query.url.is_some() || args.query.value_pattern.is_some())
    {
        return usage("expected a config subcommand");
    }
    let kind = args.value_type()?;
    let get = args.action.get || args.implicit_get();
    if args.typing.default.is_some() && !get {
        return usage("--default is only applicable to --get");
    }
    if args.query.name_only && !(args.action.list || args.action.get_regexp) {
        return usage("--name-only is only applicable to --list or --get-regexp");
    }
    if (args.source.show_origin || args.source.show_scope) && !args.reads() && !get {
        return usage("--show-origin and --show-scope are only applicable to reads");
    }
    if args.source.show_origin && args.action.get_urlmatch {
        return usage(
            "--show-origin is only applicable to --get, --get-all, --get-regexp, and --list",
        );
    }
    let scope = args.scope();
    let repo = if args.standalone() {
        None
    } else {
        crate::external_git::discover(directory)?
    };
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
    let legacy_pattern = args.typing.value.as_ref().filter(|_| {
        args.action.get
            || args.action.get_all
            || args.action.get_regexp
            || args.query.unset
            || args.query.unset_all
    });
    if args.edits.fixed_value && args.edits.replace_pattern.is_none() {
        return usage("--fixed-value only applies with 'value-pattern'");
    }
    let replacement = args
        .edits
        .replace_pattern
        .as_ref()
        .filter(|_| !args.edits.fixed_value);
    let value_pattern = match args
        .query
        .value_pattern
        .as_ref()
        .or(legacy_pattern)
        .or(replacement)
    {
        Some(raw) => match Pattern::value(os_bytes(raw)?.as_ref()) {
            Ok(pattern) => Some(pattern),
            Err(error) => {
                diagnostic!("error: {error}");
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
    let explicit = scope.is_some() || args.source.file.is_some() || args.source.blob.is_some();
    let includes = args.source.includes || (!explicit && !args.source.no_includes);
    let mut settings = if let Some(file) = &args.source.file {
        if args.action.list && !directory.join(file).try_exists()? {
            return Err(format!("unable to read config file '{}'", file.display()).into());
        }
        match &repo {
            Some(repo) => repo.config_file_settings(&directory.join(file), includes)?,
            None => config_stack::load_file(&directory.join(file), None, includes)?,
        }
    } else if let Some(blob) = &args.source.blob {
        match repo
            .as_ref()
            .ok_or("config --blob requires a repository")?
            .config_blob_settings(os_bytes(blob)?, includes)
        {
            Err(rgit_core::transport::Error::Store(error))
                if !args.action.list
                    && matches!(*error, rgit_core::store::Error::ConfigSyntax(1)) =>
            {
                diagnostic!(
                    "error: bad config line 1 in blob {}",
                    blob.to_string_lossy()
                );
                Vec::new()
            }
            result => result?,
        }
    } else {
        match &repo {
            Some(repo) => repo.config_stack(directory, scope, includes, overrides)?,
            None => config_stack::load(directory, None, scope, includes, overrides)?,
        }
    };
    if kind == Some(ValueType::Path) {
        let mut filtered = Vec::with_capacity(settings.len());
        for mut setting in settings {
            if let Some(value) = setting.entry.value.as_deref() {
                let Some(target) = config_stack::optional_path(directory, value, home.as_deref())?
                else {
                    continue;
                };
                if target.len() != value.len() {
                    setting.entry.value = Some(target.to_vec());
                }
            }
            filtered.push(setting);
        }
        settings = filtered;
    }
    if args.action.list {
        for setting in &settings {
            printer.prefix(out, setting)?;
            let key = config_query::canonical_key(&setting.entry);
            printer.pair(out, &key, setting.entry.value.as_deref(), b'=')?;
        }
        return Ok(0);
    }
    let key: &[u8] = os_bytes(args.typing.key.as_ref().ok_or("config requires a key")?)?.as_ref();
    if args.action.get_urlmatch || args.query.url.is_some() {
        let url = args
            .query
            .url
            .as_ref()
            .or(args.typing.value.as_ref())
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
            printer.prefix(out, setting)?;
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
    if args.action.get_regexp {
        let pattern = match Pattern::key(key) {
            Ok(pattern) => pattern,
            Err(error) => {
                diagnostic!("error: {error}");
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
            let value = if args.query.name_only {
                None
            } else {
                printer.value(&full, setting.entry.value.as_deref())?
            };
            printer.pair(out, &full, value.as_deref(), b' ')?;
        }
        return Ok(if found { 0 } else { 1 });
    }
    let pattern = if args.query.regexp {
        match Pattern::key(key) {
            Ok(pattern) => Some(pattern),
            Err(error) => {
                diagnostic!("error: {error}");
                return Ok(6);
            }
        }
    } else {
        config_stack::validate_key(key)?;
        None
    };
    let mut kept = Vec::new();
    for setting in settings.drain(..) {
        let matches = match &pattern {
            Some(pattern) => pattern.matches(&config_query::canonical_key(&setting.entry))?,
            None => config_stack::matches_key(&setting.entry, key)?,
        };
        if matches
            && value_pattern.as_ref().map_or(Ok(true), |p| {
                p.matches_value(setting.entry.value.as_deref())
            })?
        {
            kept.push(setting);
        }
    }
    if kept.is_empty() {
        if let Some(default) = &args.typing.default {
            let raw: &[u8] = os_bytes(default)?.as_ref();
            let raw = if kind == Some(ValueType::Path) {
                let Some(target) = config_stack::optional_path(directory, raw, home.as_deref())?
                else {
                    return Ok(1);
                };
                target
            } else {
                raw
            };
            if args.source.show_scope {
                out.write_all(b"command")?;
                out.write_all(&[printer.separator()])?;
            }
            if args.source.show_origin {
                out.write_all(b"command line:")?;
                out.write_all(&[printer.separator()])?;
            }
            let value = printer.value(key, Some(raw))?.unwrap_or_default();
            if args.query.show_names {
                printer.pair(out, key, Some(&value), b' ')?;
            } else {
                out.write_all(&value)?;
                out.write_all(&[printer.terminator()])?;
            }
            return Ok(0);
        }
        return Ok(1);
    }
    let start = if get && !args.action.all {
        kept.len() - 1
    } else {
        0
    };
    for setting in &kept[start..] {
        printer.prefix(out, setting)?;
        let full = config_query::canonical_key(&setting.entry);
        let value = printer.value(&full, setting.entry.value.as_deref())?;
        if args.query.show_names {
            printer.pair(out, &full, value.as_deref(), b' ')?;
        } else {
            out.write_all(value.as_deref().unwrap_or_default())?;
            out.write_all(&[printer.terminator()])?;
        }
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
    if args.source.blob.is_some() {
        return Err("writing config blobs is not supported".into());
    }
    let key: &[u8] = os_bytes(args.typing.key.as_ref().ok_or("config requires a key")?)?.as_ref();
    let value = if args.edits.rename_section
        || args.query.remove_section
        || args.query.unset
        || args.query.unset_all
    {
        None
    } else {
        let Some(value) = &args.typing.value else {
            return usage("setting config requires a value");
        };
        let raw = os_bytes(value)?;
        Some(match printer.kind {
            Some(kind) => {
                config_query::normalize_for_write(kind, key, raw.as_ref(), &printer.context)?
            }
            None => raw.to_vec(),
        })
    };
    let value = value.as_deref();
    let path = if let Some(file) = &args.source.file {
        Some(directory.join(file))
    } else if let Some(scope @ (Scope::Global | Scope::System)) = printer.scope {
        Some(config_stack::write_path(directory, scope)?)
    } else {
        None
    };
    let all = args.action.all || args.query.unset_all;
    if args.edits.replace_all || args.edits.rename_section {
        let edit = if args.edits.rename_section {
            let Some(new) = &args.typing.value else {
                return usage("--rename-section requires two section names");
            };
            let new = os_bytes(new)?;
            if !ConfigEdit::valid_section(new.as_ref()) {
                diagnostic!("error: invalid section name: {}", new);
                return Ok(255);
            }
            ConfigEdit::RenameSection(key, new.as_ref())
        } else {
            let filter = if let Some(pattern) = pattern {
                ConfigMatch::Pattern(pattern)
            } else if let Some(raw) = &args.edits.replace_pattern {
                ConfigMatch::Fixed(os_bytes(raw)?.as_ref())
            } else {
                ConfigMatch::All
            };
            ConfigEdit::ReplaceAll(key, value.ok_or("--replace-all requires a value")?, filter)
        };
        let changed = if let Some(path) = path {
            edit.apply_file(&path)?
        } else {
            repo.ok_or("config edit requires a repository")?
                .apply_config_edit(&edit, args.source.worktree)?
        };
        if !changed {
            diagnostic!("fatal: no such section: {}", String::from_utf8_lossy(key));
            return Ok(128);
        }
        return Ok(0);
    }
    if args.query.remove_section {
        let changed = if let Some(path) = path {
            rgit_core::write::config_file_remove_section(&path, key)?
        } else {
            LocalRepository::discover_tags(directory)?.remove_config_section(key)?
        };
        if !changed {
            diagnostic!("fatal: no such section: {}", String::from_utf8_lossy(key));
            return Ok(128);
        }
        return Ok(0);
    }
    let result = if args.action.add {
        let value = value.ok_or("--add requires a value")?;
        if let Some(path) = path {
            rgit_core::write::config_file_append(&path, key, value)
        } else {
            repo.ok_or("config --add requires a repository")?
                .config_append(key, value, args.source.worktree)
        }
    } else if let Some(path) = path {
        rgit_core::write::config_file_change_matching(&path, key, value, all, pattern)
    } else if args.source.worktree {
        repo.ok_or("worktree config requires a repository")?
            .worktree_config_change_matching(key, value, all, pattern)
    } else {
        LocalRepository::discover_tags(directory)?.config_change_matching(key, value, all, pattern)
    };
    let changed = match result {
        Err(error @ rgit_core::Error::MultipleConfigValues(_)) => {
            diagnostic!("error: {error}");
            return Ok(5);
        }
        result => result?,
    };
    Ok(if !changed && value.is_none() { 5 } else { 0 })
}

fn now() -> Result<i64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

/// Translate the command forms onto the same query and edit paths.
pub(super) fn normalize(args: &mut Vec<OsString>, command: usize) {
    let index = command + 1;
    let replacement: &[&str] = match args.get(index).and_then(|v| v.to_str()) {
        Some("get") => &["--command-form", "--get"],
        Some("unset") => &["--command-form", "--unset"],
        Some("set") => &["--command-form"],
        Some("list") => &["--command-form", "--list"],
        _ => &[],
    };
    if !replacement.is_empty() {
        args.splice(index..=index, replacement.iter().map(OsString::from));
    }
    // Legacy edits stop parsing options at the key. In particular a
    // value pattern named --global must never change the write target.
    let mut edit = false;
    let mut at = index;
    while let Some(arg) = args.get(at) {
        match arg.as_encoded_bytes() {
            b"--" => break,
            b"--replace-all" | b"--rename-section" => edit = true,
            b"--file" | b"-f" | b"--blob" | b"--type" | b"--default" | b"--url" | b"--value" => {
                at += 1;
            }
            [b'-', ..] => {}
            _ => {
                if edit {
                    args.insert(at, "--".into());
                }
                break;
            }
        }
        at += 1;
    }
    if let Some(file) = rgit_core::environment::var_os("GIT_CONFIG")
        && !args[index..].iter().take_while(|s| *s != "--").any(|s| {
            s == "--file"
                || s.as_encoded_bytes().starts_with(b"--file=")
                || s.as_encoded_bytes().starts_with(b"-f")
        })
    {
        args.splice(index..index, ["--file".into(), file]);
    }
}
