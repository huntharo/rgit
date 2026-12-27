//! Parse and edit commit message trailers without interpreting their values.
use std::{borrow::Cow, ffi::OsString, io::Read, path::Path};

use crate::{
    Error, Repository,
    fsx::{Anchor, Kind, Root},
    inspection::store_corrupt,
    store::config_stack::{self, Setting},
    write::LockFile,
};

pub const INPUT_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Default)]
pub enum Where {
    Start,
    #[default]
    End,
    Before,
    After,
}

#[derive(Clone, Copy, Default)]
pub enum Exists {
    Different,
    #[default]
    DifferentNeighbor,
    Add,
    Replace,
    Nothing,
}

#[derive(Clone, Copy, Default)]
pub struct Rule {
    pub position: Option<Where>,
    pub exists: Option<Exists>,
    pub add_missing: Option<bool>,
}

impl Rule {
    fn over(self, base: Self) -> Self {
        Self {
            position: self.position.or(base.position),
            exists: self.exists.or(base.exists),
            add_missing: self.add_missing.or(base.add_missing),
        }
    }
}

impl Where {
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value.to_ascii_lowercase().as_slice() {
            b"start" => Some(Self::Start),
            b"end" => Some(Self::End),
            b"before" => Some(Self::Before),
            b"after" => Some(Self::After),
            _ => None,
        }
    }
}

impl Exists {
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value.to_ascii_lowercase().as_slice() {
            b"addifdifferent" => Some(Self::Different),
            b"addifdifferentneighbor" => Some(Self::DifferentNeighbor),
            b"add" => Some(Self::Add),
            b"replace" => Some(Self::Replace),
            b"donothing" => Some(Self::Nothing),
            _ => None,
        }
    }
}

pub fn parse_missing(value: &[u8]) -> Option<bool> {
    match value.to_ascii_lowercase().as_slice() {
        b"add" => Some(true),
        b"donothing" => Some(false),
        _ => None,
    }
}

/// Signoffs use the committer, independent of the author and trailer aliases.
pub fn signoff(input: &[u8], who: &crate::write::Signature) -> Vec<u8> {
    let line = [
        b"Signed-off-by: ".as_slice(),
        &who.name,
        b" <",
        &who.email,
        b">",
    ]
    .concat();
    // Git appends to a trailer block or a cherry-pick origin line. Keep
    // existing bytes, including any nonstandard trailer separators.
    let body = input.trim_ascii_end();
    let last = body.rsplit(|&b| b == b'\n').next().unwrap_or_default();
    if last == line {
        return input.to_vec();
    }
    let mut result = body.to_vec();
    if !body.is_empty() {
        result.push(b'\n');
        if !last.starts_with(b"(cherry picked from commit ")
            && message_trailers(body, &Config::default()).is_empty()
        {
            result.push(b'\n');
        }
    }
    result.extend_from_slice(&line);
    result.push(b'\n');
    result
}

pub struct Addition {
    pub input: Vec<u8>,
    pub rule: Rule,
}

#[derive(Default)]
pub struct Options {
    pub only_trailers: bool,
    pub only_input: bool,
    pub unfold: bool,
    pub additions: Vec<Addition>,
}

#[derive(Default)]
struct NamedRule {
    alias: Vec<u8>,
    key: Option<Vec<u8>>,
    rule: Rule,
    command: bool,
}

pub struct Config {
    separators: Vec<u8>,
    default: Rule,
    named: Vec<NamedRule>,
    comment: Vec<u8>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            separators: vec![b':'],
            default: Rule::default(),
            named: Vec::new(),
            comment: vec![b'#'],
        }
    }
}

impl Config {
    /// The configured comment string (`core.commentChar`), `#` by default.
    pub fn comment(&self) -> &[u8] {
        &self.comment
    }

    pub fn load(
        repo: Option<&Repository>,
        directory: &Path,
        overrides: &[OsString],
    ) -> Result<Self, Error> {
        Self::from_settings(&config_stack::load(
            directory,
            repo.map(|repo| &repo.inner),
            None,
            true,
            overrides,
        )?)
    }

    fn from_settings(settings: &[Setting]) -> Result<Self, Error> {
        let mut config = Self::default();
        for setting in settings {
            let entry = &setting.entry;
            let value = entry.value.as_deref().unwrap_or_default();
            if entry.section.as_ref() == b"core"
                && matches!(&entry.name[..], b"commentchar" | b"commentstring")
                && !value.is_empty()
                && value != b"auto"
            {
                config.comment = value.to_vec();
            }
            if entry.section.as_ref() != b"trailer" {
                continue;
            }
            let rule = if let Some(alias) = &entry.subsection {
                let index = config
                    .named
                    .iter()
                    .position(|rule| rule.alias.eq_ignore_ascii_case(alias))
                    .unwrap_or_else(|| {
                        config.named.push(NamedRule {
                            alias: alias.to_vec(),
                            ..NamedRule::default()
                        });
                        config.named.len() - 1
                    });
                let named = &mut config.named[index];
                match entry.name.as_slice() {
                    b"key" => named.key = Some(value.to_vec()),
                    b"command" | b"cmd" => named.command = true,
                    _ => {}
                }
                &mut named.rule
            } else {
                if entry.name == b"separators" && !value.is_empty() {
                    config.separators = value.to_vec();
                }
                &mut config.default
            };
            let invalid = || store_corrupt("Invalid trailer configuration");
            match entry.name.as_slice() {
                b"where" => rule.position = Some(Where::parse(value).ok_or_else(invalid)?),
                b"ifexists" => rule.exists = Some(Exists::parse(value).ok_or_else(invalid)?),
                b"ifmissing" => rule.add_missing = Some(parse_missing(value).ok_or_else(invalid)?),
                _ => {}
            }
        }
        Ok(config)
    }

    fn named(&self, key: &[u8]) -> Option<&NamedRule> {
        self.named.iter().find(|rule| {
            rule.alias.eq_ignore_ascii_case(key)
                || rule
                    .key
                    .as_deref()
                    .is_some_and(|other| self.normal_key(other).eq_ignore_ascii_case(key))
        })
    }

    fn normal_key<'a>(&self, key: &'a [u8]) -> &'a [u8] {
        key.split(|byte| self.separators.contains(byte))
            .next()
            .unwrap_or(key)
            .trim_ascii()
    }
}

#[derive(Clone)]
pub struct Trailer<'a> {
    pub key: &'a [u8],
    pub value: Cow<'a, [u8]>,
    separator: Option<&'a [u8]>,
}

enum Line<'a> {
    Trailer(Trailer<'a>),
    Text(&'a [u8]),
}

struct Block<'a> {
    prefix: &'a [u8],
    lines: Vec<Line<'a>>,
    suffix: &'a [u8],
}

impl<'a> Block<'a> {
    fn find(input: &'a [u8], config: &Config, divider: bool) -> Self {
        let mut offset = 0;
        let mut lines = Vec::new();
        for line in input.split_inclusive(|&byte| byte == b'\n') {
            let clean = line.strip_suffix(b"\n").unwrap_or(line);
            if divider
                && clean.starts_with(b"---")
                && clean.get(3).is_none_or(u8::is_ascii_whitespace)
            {
                break;
            }
            lines.push((offset, line));
            offset += line.len();
        }
        while lines.last().is_some_and(|(_, line)| {
            line.trim_ascii().is_empty() || line.starts_with(&config.comment)
        }) {
            if let Some((start, _)) = lines.pop() {
                offset = start;
            }
        }
        let mut block = Self {
            prefix: &input[..offset],
            lines: Vec::new(),
            suffix: &input[offset..],
        };
        let Some(blank) = lines
            .iter()
            .rposition(|(_, line)| line.trim_ascii().is_empty())
        else {
            return block;
        };
        let tail = &lines[blank + 1..];
        let mut count = 0;
        let mut other = 0;
        let mut recognized = false;
        for &(_, raw) in tail {
            let line = raw.strip_suffix(b"\n").unwrap_or(raw);
            if line.starts_with(b"(cherry picked from commit ") {
                // Counts toward block detection but has no key or value.
                count += 1;
                recognized = true;
                block.lines.push(Line::Text(raw));
            } else if let Some(trailer) = parse_line(line, &config.separators) {
                count += 1;
                recognized |= trailer.key.eq_ignore_ascii_case(b"Signed-off-by")
                    || config.named(trailer.key).is_some();
                block.lines.push(Line::Trailer(trailer));
            } else if line.first().is_some_and(u8::is_ascii_whitespace)
                && let Some(Line::Trailer(trailer)) = block.lines.last_mut()
            {
                let value = trailer.value.to_mut();
                value.push(b'\n');
                value.extend_from_slice(line);
            } else {
                other += usize::from(!line.starts_with(&config.comment));
                block.lines.push(Line::Text(raw));
            }
        }
        if count > 0 && (other == 0 || (recognized && count * 3 >= other)) {
            block.prefix = &input[..tail[0].0];
        } else {
            block.lines.clear();
        }
        block
    }
}

fn parse_line<'a>(line: &'a [u8], separators: &[u8]) -> Option<Trailer<'a>> {
    let pos = line.iter().position(|byte| separators.contains(byte))?;
    let key = line[..pos].trim_ascii_end();
    if key.is_empty()
        || !key
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    {
        return None;
    }
    Some(Trailer {
        key,
        value: Cow::Borrowed(line[pos + 1..].trim_ascii()),
        separator: None,
    })
}

fn unfold(value: &[u8]) -> Vec<u8> {
    value
        .split(|&byte| byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .collect::<Vec<_>>()
        .join(&b' ')
}

pub fn message_trailers<'a>(message: &'a [u8], config: &Config) -> Vec<Trailer<'a>> {
    Block::find(message, config, false)
        .lines
        .into_iter()
        .filter_map(|line| match line {
            Line::Trailer(mut trailer) => {
                if trailer.value.contains(&b'\n') {
                    trailer.value = Cow::Owned(unfold(&trailer.value));
                }
                Some(trailer)
            }
            Line::Text(_) => None,
        })
        .collect()
}

/// Presentation options for a message's trailer block, as used by
/// `%(trailers[:...])` in reference and pretty formats.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Display {
    pub only: bool,
    pub unfold: bool,
    /// Keys to keep, compared case-insensitively.
    pub keys: Vec<Vec<u8>>,
    pub key_only: bool,
    pub value_only: bool,
    /// Placed between entries instead of after each one.
    pub separator: Option<Vec<u8>>,
    pub key_value_separator: Option<Vec<u8>>,
}

impl Display {
    /// Each key enables only-trailers until a later explicit only=false.
    pub fn select_key(&mut self, key: &[u8]) {
        self.keys.push(key.to_vec());
        self.only = true;
    }

    fn raw(&self) -> bool {
        !self.only
            && !self.unfold
            && self.keys.is_empty()
            && !self.key_only
            && !self.value_only
            && self.separator.is_none()
            && self.key_value_separator.is_none()
    }
}

enum DisplayItem<'a> {
    Trailer { key: &'a [u8], value: Vec<u8> },
    Text(&'a [u8]),
}

/// Render the trailer block of `message` (a commit or tag message body,
/// headers excluded). Text lines inside the block are kept unless `only`.
pub fn display(message: &[u8], config: &Config, options: &Display) -> Vec<u8> {
    let block = Block::find(message, config, false);
    if block.lines.is_empty() {
        return Vec::new();
    }
    let start = block.prefix.len();
    let end = message.len() - block.suffix.len();
    let text = &message[start..end];
    if options.raw() {
        let mut out = text.to_vec();
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        return out;
    }
    let mut items = Vec::new();
    for raw in text.split_inclusive(|&byte| byte == b'\n') {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        if let Some(pos) = line.iter().position(|b| config.separators.contains(b))
            && parse_line(line, &config.separators).is_some()
        {
            items.push(DisplayItem::Trailer {
                key: line[..pos].trim_ascii(),
                value: line[pos + 1..].trim_ascii_start().to_vec(),
            });
        } else if line.first().is_some_and(u8::is_ascii_whitespace)
            && let Some(DisplayItem::Trailer { value, .. }) = items.last_mut()
        {
            if options.unfold {
                while value.last().is_some_and(|b| *b == b'\n') {
                    value.pop();
                }
                value.push(b' ');
                value.extend_from_slice(line.trim_ascii_start());
            } else {
                value.push(b'\n');
                value.extend_from_slice(line);
            }
        } else {
            items.push(DisplayItem::Text(line));
        }
    }
    let mut out = Vec::new();
    let mut first = true;
    for item in items {
        let piece = match item {
            DisplayItem::Trailer { key, value } => {
                if !options.keys.is_empty()
                    && !options.keys.iter().any(|wanted| {
                        wanted
                            .strip_suffix(b":")
                            .unwrap_or(wanted)
                            .eq_ignore_ascii_case(key)
                    })
                {
                    continue;
                }
                let mut piece = Vec::new();
                if !options.value_only {
                    piece.extend_from_slice(key);
                }
                if !options.key_only && !options.value_only {
                    piece
                        .extend_from_slice(options.key_value_separator.as_deref().unwrap_or(b": "));
                }
                if !options.key_only {
                    piece.extend_from_slice(&value);
                }
                piece
            }
            DisplayItem::Text(_) if options.only => continue,
            DisplayItem::Text(line) => line.to_vec(),
        };
        match &options.separator {
            Some(separator) => {
                if !first {
                    out.extend_from_slice(separator);
                }
                out.extend_from_slice(&piece);
            }
            None => {
                out.extend_from_slice(&piece);
                out.push(b'\n');
            }
        }
        first = false;
    }
    out
}

pub fn interpret(input: &[u8], options: &Options, config: &Config) -> Result<Vec<u8>, Error> {
    let Block {
        prefix,
        mut lines,
        suffix,
    } = Block::find(input, config, true);
    if options.only_input && !options.additions.is_empty() {
        return Err(store_corrupt(
            "--trailer cannot be combined with --only-input",
        ));
    }
    if !options.only_input {
        if config.named.iter().any(|rule| rule.command) {
            return Err(Error::UnsupportedCapability("external trailer commands"));
        }
        let mut separators = config.separators.clone();
        separators.push(b'=');
        for addition in &options.additions {
            let input = addition.input.trim_ascii();
            let mut trailer = if input.iter().any(|byte| separators.contains(byte)) {
                parse_line(input, &separators).ok_or_else(|| store_corrupt("Invalid trailer"))?
            } else {
                Trailer {
                    key: input,
                    value: Cow::Borrowed(b""),
                    separator: None,
                }
            };
            if trailer.key.is_empty()
                || !trailer
                    .key
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
            {
                return Err(store_corrupt("Invalid trailer key"));
            }
            let named = config.named(trailer.key);
            if let Some(key) = named.and_then(|rule| rule.key.as_deref()) {
                trailer.key = config.normal_key(key);
                trailer.separator = key
                    .get(trailer.key.len()..)
                    .filter(|suffix| !suffix.is_empty());
            }
            let rule = addition
                .rule
                .over(named.map_or(Rule::default(), |named| named.rule))
                .over(config.default);
            insert(&mut lines, trailer, rule, config);
        }
    }
    let mut result = Vec::new();
    if !options.only_trailers {
        result.extend_from_slice(prefix);
        if !result.is_empty() && !result.ends_with(b"\n") {
            result.push(b'\n');
        }
        let has_blank = prefix
            .strip_suffix(b"\n")
            .unwrap_or(prefix)
            .rsplit(|&byte| byte == b'\n')
            .next()
            .is_some_and(|line| !prefix.is_empty() && line.trim_ascii().is_empty());
        if !has_blank {
            result.push(b'\n');
        }
    }
    for line in lines {
        match line {
            Line::Trailer(trailer) => {
                result.extend_from_slice(trailer.key);
                if let Some(separator) = trailer.separator {
                    result.extend_from_slice(separator);
                } else {
                    result.extend([config.separators[0], b' ']);
                }
                if options.unfold {
                    result.extend(unfold(&trailer.value));
                } else {
                    result.extend_from_slice(&trailer.value);
                }
                result.push(b'\n');
            }
            Line::Text(text) if !options.only_trailers => result.extend_from_slice(text),
            Line::Text(_) => {}
        }
    }
    if !options.only_trailers {
        result.extend_from_slice(suffix);
        if !result.ends_with(b"\n") {
            result.push(b'\n');
        }
    }
    Ok(result)
}

fn insert<'a>(lines: &mut Vec<Line<'a>>, trailer: Trailer<'a>, rule: Rule, config: &Config) {
    let matching = |line: &Line<'_>| match line {
        Line::Trailer(row) => {
            row.key.eq_ignore_ascii_case(trailer.key)
                || config
                    .named(row.key)
                    .and_then(|named| named.key.as_deref())
                    .is_some_and(|key| config.normal_key(key).eq_ignore_ascii_case(trailer.key))
        }
        Line::Text(_) => false,
    };
    let equal = |line: &Line<'_>| {
        matching(line)
            && matches!(line, Line::Trailer(row) if row.value.eq_ignore_ascii_case(&trailer.value))
    };
    let position = rule.position.unwrap_or_default();
    let forward = matches!(position, Where::Start | Where::Before);
    let nearest = if forward {
        lines.iter().position(matching)
    } else {
        lines.iter().rposition(matching)
    };
    let mut index = match position {
        Where::Start => 0,
        Where::End => lines.len(),
        Where::Before => nearest.unwrap_or(0),
        Where::After => nearest.map_or(lines.len(), |index| index + 1),
    };
    if let Some(found) = nearest {
        match rule.exists.unwrap_or_default() {
            Exists::Nothing => return,
            Exists::Different if lines.iter().any(equal) => return,
            Exists::DifferentNeighbor
                if index
                    .checked_sub(1)
                    .and_then(|i| lines.get(i))
                    .is_some_and(equal)
                    || lines.get(index).is_some_and(equal) =>
            {
                return;
            }
            Exists::Replace => {
                lines.remove(found);
                index -= usize::from(found < index);
            }
            _ => {}
        }
    } else if !rule.add_missing.unwrap_or(true) {
        return;
    }
    lines.insert(index, Line::Trailer(trailer));
}

pub fn interpret_file(
    path: &Path,
    options: &Options,
    config: &Config,
    in_place: bool,
) -> Result<Vec<u8>, Error> {
    let leaf = path
        .file_name()
        .ok_or_else(|| store_corrupt("Trailer input must name a file"))?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root = Anchor::open(parent, Root::ExplicitDiff)?;
    let name = leaf.as_encoded_bytes();
    let (file, previous) = root.open_read(name)?;
    if !matches!(previous.kind, Kind::File { .. }) {
        return Err(Error::InvalidPath(name.to_vec()));
    }
    let permissions = file.metadata()?.permissions();
    let mut input = Vec::new();
    file.take((INPUT_LIMIT + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > INPUT_LIMIT {
        return Err(crate::store::Error::Limit("trailer input").into());
    }
    let result = interpret(&input, options, config)?;
    if !in_place {
        return Ok(result);
    }
    let mut lock = LockFile::acquire_at(&root, name, crate::fsx::FsyncComponent::Worktree)?;
    let confirm = || {
        let current = crate::store::read_optional(&root, name, INPUT_LIMIT)?;
        if root.lstat(name)? != Some(previous) || current.as_deref() != Some(&input) {
            return Err(store_corrupt("Trailer input changed during editing"));
        }
        Ok(())
    };
    confirm()?;
    lock.write_all(&result)?;
    lock.set_permissions(permissions)?;
    lock.sync_content()?;
    crate::write::failpoint("trailers.before-publish")?;
    confirm()?;
    lock.publish_synced()?;
    Ok(Vec::new())
}
