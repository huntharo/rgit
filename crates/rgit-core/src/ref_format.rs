//! Reference listing formats shared by `for-each-ref`, `branch --format`
//! and `tag --format`.
//!
//! The engine has three pure stages: [`Format::parse`] builds a tree of
//! literals, atoms and `%(if)`/`%(align)` groups; [`Repository::ref_rows`]
//! selects, filters and sorts references; and rendering evaluates each atom
//! against one reference. Callers own presentation of the returned rows.

mod divergence;
mod reachability;
mod structure;
mod width;
pub use width::display_width;

use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    date_format::Date,
    inspection::{IdMap, InspectionObjects, object_link},
    log_show::{Commit, Person, commit_subject, split_message},
    store::{config::Config, glob::wild, refs::Listed},
    trailers,
};

#[derive(Debug)]
pub struct MalformedFormat(String);

impl std::fmt::Display for MalformedFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "malformed format string %({}", self.0)
    }
}

impl std::error::Error for MalformedFormat {}

pub enum RefWarning {
    BadName(Vec<u8>),
    NonCommit(ObjectId, ObjectKind),
    Broken(Vec<u8>),
}

fn usage(message: impl Into<String>) -> Error {
    Error::Other(message.into().into())
}

/// How a reference-like name is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name {
    Full,
    Short,
    /// Remove leading components; a negative count keeps that many trailing ones.
    Lstrip(i64),
    /// Remove trailing components; a negative count keeps that many leading ones.
    Rstrip(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tracking {
    Name(Name),
    RemoteName,
    RemoteRef,
    Track { brackets: bool },
    TrackShort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abbrev {
    Full,
    Short(Option<usize>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Author,
    Committer,
    Tagger,
    /// The committer of a commit or the tagger of a tag.
    Creator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersonPart {
    Whole,
    Name {
        mailmap: bool,
    },
    Email {
        trim: bool,
        local: bool,
        mailmap: bool,
    },
    Date(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DescribeAtom {
    pub tags: bool,
    pub abbrev: Option<usize>,
    pub patterns: Vec<Vec<u8>>,
    pub exclude: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contents {
    All,
    Subject,
    Body,
    Signature,
    Size,
    Lines(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Field {
    RefName(Name),
    Symref(Name),
    Upstream(Tracking),
    Push(Tracking),
    Head,
    WorktreePath,
    AheadBehind(String),
    ObjectName(Abbrev),
    ObjectType,
    ObjectSize {
        disk: bool,
    },
    Tree(Abbrev),
    Parent(Abbrev),
    NumParent,
    Object,
    Type,
    Tag,
    Person(Role, PersonPart),
    Contents(Contents),
    Trailers(trailers::Display),
    Raw {
        size: bool,
    },
    Describe(DescribeAtom),
    /// Colors are emitted only for terminals; plain listings drop them.
    Color,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Atom {
    /// `%(*name)`: evaluate against the fully peeled object of a tag.
    pub deref: bool,
    pub field: Field,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    NonEmpty,
    Equals(Vec<u8>),
    NotEquals(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Literal(Vec<u8>),
    Atom(Atom),
    If {
        condition: Condition,
        test: Vec<Node>,
        then: Vec<Node>,
        otherwise: Vec<Node>,
    },
    Align {
        width: usize,
        position: Position,
        body: Vec<Node>,
    },
}

impl Node {
    fn uses(&self, needs: fn(&Field) -> bool) -> bool {
        match self {
            Self::Literal(_) => false,
            Self::Atom(atom) => needs(&atom.field),
            Self::If {
                test,
                then,
                otherwise,
                ..
            } => test
                .iter()
                .chain(then)
                .chain(otherwise)
                .any(|node| node.uses(needs)),
            Self::Align { body, .. } => body.iter().any(|node| node.uses(needs)),
        }
    }

    fn uses_atom(&self, needs: fn(&Atom) -> bool) -> bool {
        match self {
            Self::Literal(_) => false,
            Self::Atom(atom) => needs(atom),
            Self::If {
                test,
                then,
                otherwise,
                ..
            } => test
                .iter()
                .chain(then)
                .chain(otherwise)
                .any(|node| node.uses_atom(needs)),
            Self::Align { body, .. } => body.iter().any(|node| node.uses_atom(needs)),
        }
    }
}

/// A parsed `--format` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub nodes: Vec<Node>,
}

enum Frame {
    If {
        condition: Condition,
        test: Vec<Node>,
        then: Option<Vec<Node>>,
        otherwise: Option<Vec<Node>>,
    },
    Align {
        width: usize,
        position: Position,
        body: Vec<Node>,
    },
}

impl Frame {
    fn target(&mut self) -> &mut Vec<Node> {
        match self {
            Self::If {
                test,
                then,
                otherwise,
                ..
            } => match (then, otherwise) {
                (_, Some(otherwise)) => otherwise,
                (Some(then), None) => then,
                (None, None) => test,
            },
            Self::Align { body, .. } => body,
        }
    }
}

/// Expand `%%`, `%n` and `%xNN` inside an atom argument.
fn expand_argument(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if bytes.get(i + 1) == Some(&b'n') {
                out.push(b'\n');
                i += 2;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'%') {
                out.push(b'%');
                i += 2;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'x')
                && let Some(hex) = value.get(i + 2..i + 4)
                && let Ok(byte) = u8::from_str_radix(hex, 16)
            {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn parse_count(value: &str, atom: &str) -> Result<i64, Error> {
    value
        .parse::<i64>()
        .map_err(|_| usage(format!("Integer value expected refname:{atom}")))
}

fn parse_name(option: Option<&str>, atom: &str) -> Result<Name, Error> {
    Ok(match option {
        None => Name::Full,
        Some("short") => Name::Short,
        Some(value) => {
            if let Some(count) = value
                .strip_prefix("lstrip=")
                .or_else(|| value.strip_prefix("strip="))
            {
                Name::Lstrip(parse_count(count, value)?)
            } else if let Some(count) = value.strip_prefix("rstrip=") {
                Name::Rstrip(parse_count(count, value)?)
            } else {
                return Err(usage(format!("unrecognized %({atom}) argument: {value}")));
            }
        }
    })
}

fn parse_tracking(option: Option<&str>, atom: &str) -> Result<Tracking, Error> {
    Ok(match option {
        Some("remotename") => Tracking::RemoteName,
        Some("remoteref") => Tracking::RemoteRef,
        Some("trackshort") => Tracking::TrackShort,
        Some("track") => Tracking::Track { brackets: true },
        Some("track,nobracket" | "nobracket,track") => Tracking::Track { brackets: false },
        other => Tracking::Name(parse_name(other, atom)?),
    })
}

fn parse_abbrev(option: Option<&str>, atom: &str) -> Result<Abbrev, Error> {
    Ok(match option {
        None => Abbrev::Full,
        Some("short") => Abbrev::Short(None),
        Some(value) => {
            let Some(length) = value.strip_prefix("short=") else {
                return Err(usage(format!("unrecognized %({atom}) argument: {value}")));
            };
            match length.parse::<usize>() {
                Ok(length) if length > 0 => Abbrev::Short(Some(length)),
                _ => {
                    return Err(usage(format!(
                        "positive value expected '{length}' in %({atom}:{value})"
                    )));
                }
            }
        }
    })
}

fn parse_bool(value: Option<&str>) -> Result<bool, Error> {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("true" | "yes" | "on" | "1") => Ok(true),
        Some("false" | "no" | "off" | "0") => Ok(false),
        Some(other) => Err(usage(format!("invalid boolean value '{other}'"))),
    }
}

fn parse_trailers(option: Option<&str>) -> Result<trailers::Display, Error> {
    let mut display = trailers::Display::default();
    let Some(option) = option else {
        return Ok(display);
    };
    for part in option.split(',') {
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (part, None),
        };
        match key {
            "only" => display.only = parse_bool(value)?,
            "unfold" => display.unfold = parse_bool(value)?,
            "keyonly" => display.key_only = parse_bool(value)?,
            "valueonly" => display.value_only = parse_bool(value)?,
            "key" => {
                let value = value.ok_or_else(|| usage("expected %(trailers:key=<value>)"))?;
                display.select_key(value.as_bytes());
            }
            "separator" => display.separator = value.map(expand_argument),
            "key_value_separator" => display.key_value_separator = value.map(expand_argument),
            _ => return Err(usage(format!("unknown %(trailers) argument: {part}"))),
        }
    }
    Ok(display)
}

pub fn parse_describe(option: Option<&str>) -> Result<DescribeAtom, Error> {
    let mut atom = DescribeAtom::default();
    let Some(option) = option else {
        return Ok(atom);
    };
    for part in option.split(',') {
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (part, None),
        };
        match key {
            "tags" => atom.tags = parse_bool(value)?,
            "abbrev" => {
                let value = value.ok_or_else(|| usage("expected %(describe:abbrev=<number>)"))?;
                let length = value.parse::<usize>().map_err(|_| {
                    usage(format!(
                        "non-negative integer expected '{value}' in %(describe:abbrev={value})"
                    ))
                })?;
                atom.abbrev = Some(length);
            }
            "match" => {
                let value = value.ok_or_else(|| usage("expected %(describe:match=<pattern>)"))?;
                atom.patterns.push(value.as_bytes().to_vec());
            }
            "exclude" => {
                let value = value.ok_or_else(|| usage("expected %(describe:exclude=<pattern>)"))?;
                atom.exclude.push(value.as_bytes().to_vec());
            }
            _ => return Err(usage(format!("unrecognized %(describe) argument: {part}"))),
        }
    }
    Ok(atom)
}

fn parse_person(role: Role, rest: &str, option: Option<&str>) -> Result<Field, Error> {
    let part = match rest {
        "" => {
            if option.is_some() {
                return Err(usage("unrecognized person atom argument"));
            }
            PersonPart::Whole
        }
        "name" => {
            let mut mailmap = false;
            for value in option.into_iter().flat_map(|value| value.split(',')) {
                match value {
                    "mailmap" => mailmap = true,
                    _ => return Err(usage(format!("unrecognized name option: {value}"))),
                }
            }
            PersonPart::Name { mailmap }
        }
        "email" => {
            let (mut trim, mut local, mut mailmap) = (false, false, false);
            for value in option.into_iter().flat_map(|value| value.split(',')) {
                match value {
                    "trim" => trim = true,
                    "localpart" => local = true,
                    "mailmap" => mailmap = true,
                    _ => return Err(usage(format!("unrecognized email option: {value}"))),
                }
            }
            PersonPart::Email {
                trim,
                local,
                mailmap,
            }
        }
        "date" => {
            Date::parse(option)?;
            PersonPart::Date(option.unwrap_or("default").to_owned())
        }
        _ => return Err(usage("unknown person atom")),
    };
    Ok(Field::Person(role, part))
}

impl Atom {
    /// Parse the text between `%(` and `)`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let (deref, text) = match text.strip_prefix('*') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (name, option) = match text.split_once(':') {
            Some((name, option)) => (name, Some(option)),
            None => (text, None),
        };
        let no_option = |field: Field| {
            if option.is_some() {
                Err(usage(format!("%({name}) does not take arguments")))
            } else {
                Ok(field)
            }
        };
        let field = match name {
            "refname" => Field::RefName(parse_name(option, name)?),
            "symref" => Field::Symref(parse_name(option, name)?),
            "upstream" => Field::Upstream(parse_tracking(option, name)?),
            "push" => Field::Push(parse_tracking(option, name)?),
            "HEAD" => no_option(Field::Head)?,
            "worktreepath" => no_option(Field::WorktreePath)?,
            "ahead-behind" => Field::AheadBehind(
                option
                    .filter(|base| !base.is_empty())
                    .ok_or_else(|| usage("ahead-behind requires a base commit"))?
                    .to_owned(),
            ),
            "objectname" => Field::ObjectName(parse_abbrev(option, name)?),
            "objecttype" => no_option(Field::ObjectType)?,
            "objectsize" => match option {
                None => Field::ObjectSize { disk: false },
                Some("disk") => Field::ObjectSize { disk: true },
                Some(value) => {
                    return Err(usage(format!(
                        "unrecognized %(objectsize) argument: {value}"
                    )));
                }
            },
            "tree" => Field::Tree(parse_abbrev(option, name)?),
            "parent" => Field::Parent(parse_abbrev(option, name)?),
            "numparent" => no_option(Field::NumParent)?,
            "object" => no_option(Field::Object)?,
            "type" => no_option(Field::Type)?,
            "tag" => no_option(Field::Tag)?,
            "subject" => no_option(Field::Contents(Contents::Subject))?,
            "body" => no_option(Field::Contents(Contents::Body))?,
            "contents" => Field::Contents(match option {
                None => Contents::All,
                Some("subject") => Contents::Subject,
                Some("body") => Contents::Body,
                Some("signature") => Contents::Signature,
                Some("size") => Contents::Size,
                Some(value) => {
                    let Some(count) = value.strip_prefix("lines=") else {
                        return Err(usage(format!("unrecognized %(contents) argument: {value}")));
                    };
                    Contents::Lines(count.parse::<usize>().map_err(|_| {
                        usage(format!("positive value expected contents:lines={count}"))
                    })?)
                }
            }),
            "trailers" => Field::Trailers(parse_trailers(option)?),
            "raw" => match option {
                None => Field::Raw { size: false },
                Some("size") => Field::Raw { size: true },
                Some(value) => return Err(usage(format!("unrecognized %(raw) argument: {value}"))),
            },
            "describe" => Field::Describe(parse_describe(option)?),
            "color" => {
                if option.is_none() {
                    return Err(usage("expected format: %(color:<color>)"));
                }
                Field::Color
            }
            _ => {
                let person = [
                    ("author", Role::Author),
                    ("committer", Role::Committer),
                    ("tagger", Role::Tagger),
                    ("creator", Role::Creator),
                ]
                .into_iter()
                .find_map(|(prefix, role)| name.strip_prefix(prefix).map(|rest| (role, rest)));
                match person {
                    Some((role, rest)) => {
                        if role == Role::Creator && !rest.is_empty() && rest != "date" {
                            return Err(usage(format!("unknown field name: {name}")));
                        }
                        parse_person(role, rest, option)
                            .map_err(|_| usage(format!("unknown field name: {text}")))?
                    }
                    None => return Err(usage(format!("unknown field name: {text}"))),
                }
            }
        };
        Ok(Self { deref, field })
    }

    fn numeric(&self) -> bool {
        matches!(
            self.field,
            Field::ObjectSize { .. }
                | Field::NumParent
                | Field::Contents(Contents::Size)
                | Field::Raw { size: true }
                | Field::Person(_, PersonPart::Date(_))
        )
    }
}

fn parse_align(option: Option<&str>) -> Result<(usize, Position), Error> {
    let mut width = None;
    let mut position = Position::Left;
    for part in option.into_iter().flat_map(|value| value.split(',')) {
        let part = part.trim();
        let value = part
            .strip_prefix("width=")
            .or_else(|| part.strip_prefix("position="))
            .unwrap_or(part);
        match value {
            "left" => position = Position::Left,
            "middle" => position = Position::Middle,
            "right" => position = Position::Right,
            number => {
                width = Some(
                    number
                        .parse::<usize>()
                        .map_err(|_| usage(format!("unrecognized %(align) argument: {part}")))?,
                );
            }
        }
    }
    Ok((
        width.ok_or_else(|| usage("positive width expected with the %(align) atom"))?,
        position,
    ))
}

impl Format {
    /// Parse a format. Literal text keeps `%%` and `%xNN` escapes; atoms
    /// are written `%(name[:options])`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut stack: Vec<Frame> = Vec::new();
        let mut nodes = Vec::new();
        let mut literal = Vec::new();
        let mut rest = text;
        fn push(stack: &mut [Frame], nodes: &mut Vec<Node>, node: Node) {
            match stack.last_mut() {
                Some(frame) => frame.target().push(node),
                None => nodes.push(node),
            }
        }
        fn flush(stack: &mut [Frame], nodes: &mut Vec<Node>, literal: &mut Vec<u8>) {
            if !literal.is_empty() {
                push(stack, nodes, Node::Literal(std::mem::take(literal)));
            }
        }
        while let Some(pos) = rest.find('%') {
            literal.extend_from_slice(&rest.as_bytes()[..pos]);
            rest = &rest[pos + 1..];
            if let Some(after) = rest.strip_prefix('(') {
                let (key, after) = after
                    .split_once(')')
                    .ok_or_else(|| Error::Other(Box::new(MalformedFormat(after.to_owned()))))?;
                rest = after;
                flush(&mut stack, &mut nodes, &mut literal);
                let (name, option) = match key.split_once(':') {
                    Some((name, option)) => (name, Some(option)),
                    None => (key, None),
                };
                match name {
                    "if" => {
                        let condition = match option {
                            None => Condition::NonEmpty,
                            Some(value) => {
                                if let Some(value) = value.strip_prefix("equals=") {
                                    Condition::Equals(value.as_bytes().to_vec())
                                } else if let Some(value) = value.strip_prefix("notequals=") {
                                    Condition::NotEquals(value.as_bytes().to_vec())
                                } else {
                                    return Err(usage(format!(
                                        "unrecognized %(if) argument: {value}"
                                    )));
                                }
                            }
                        };
                        stack.push(Frame::If {
                            condition,
                            test: Vec::new(),
                            then: None,
                            otherwise: None,
                        });
                    }
                    "then" => match stack.last_mut() {
                        Some(Frame::If {
                            then, otherwise, ..
                        }) => {
                            if otherwise.is_some() {
                                return Err(usage("format: %(then) atom used after %(else)"));
                            }
                            if then.is_some() {
                                return Err(usage("format: %(then) atom used more than once"));
                            }
                            *then = Some(Vec::new());
                        }
                        _ => {
                            return Err(usage("format: %(then) atom used without a %(if) atom"));
                        }
                    },
                    "else" => match stack.last_mut() {
                        Some(Frame::If {
                            then: Some(_),
                            otherwise,
                            ..
                        }) => {
                            if otherwise.is_some() {
                                return Err(usage("format: %(else) atom used more than once"));
                            }
                            *otherwise = Some(Vec::new());
                        }
                        Some(Frame::If { then: None, .. }) => {
                            return Err(usage("format: %(else) atom used without a %(then) atom"));
                        }
                        _ => {
                            return Err(usage("format: %(else) atom used without an %(if) atom"));
                        }
                    },
                    "end" => {
                        let node = match stack.pop() {
                            Some(Frame::If {
                                condition,
                                test,
                                then,
                                otherwise,
                            }) => Node::If {
                                condition,
                                test,
                                then: then.ok_or_else(|| {
                                    usage("format: %(if) atom used without a %(then) atom")
                                })?,
                                otherwise: otherwise.unwrap_or_default(),
                            },
                            Some(Frame::Align {
                                width,
                                position,
                                body,
                            }) => Node::Align {
                                width,
                                position,
                                body,
                            },
                            None => {
                                return Err(usage(
                                    "format: %(end) atom used without corresponding atom",
                                ));
                            }
                        };
                        push(&mut stack, &mut nodes, node);
                    }
                    "align" => {
                        let (width, position) = parse_align(option)?;
                        stack.push(Frame::Align {
                            width,
                            position,
                            body: Vec::new(),
                        });
                    }
                    _ => push(&mut stack, &mut nodes, Node::Atom(Atom::parse(key)?)),
                }
            } else if let Some(after) = rest.strip_prefix('%') {
                literal.push(b'%');
                rest = after;
            } else if let Some(hex) = rest.get(..2)
                && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                && let Ok(value) = u8::from_str_radix(hex, 16)
            {
                literal.push(value);
                rest = &rest[2..];
            } else {
                literal.push(b'%');
            }
        }
        literal.extend_from_slice(rest.as_bytes());
        flush(&mut stack, &mut nodes, &mut literal);
        if !stack.is_empty() {
            return Err(usage("format: %(end) atom missing"));
        }
        Ok(Self { nodes })
    }
}

/// One `--sort` key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub atom: Atom,
    pub descending: bool,
    pub version: bool,
}

impl SortKey {
    pub fn parse(text: &str) -> Result<Self, Error> {
        let (descending, text) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (version, text) = match text
            .strip_prefix("version:")
            .or_else(|| text.strip_prefix("v:"))
        {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        Ok(Self {
            atom: Atom::parse(text)?,
            descending,
            version,
        })
    }
}

/// Which references a listing starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefSource {
    /// All refs under `refs/`; patterns are prefixes or globs on full names.
    All,
    /// Branch listing; patterns are globs on the short name. The detached
    /// HEAD appears first when local branches are selected.
    Branches { locals: bool, remotes: bool },
    /// Tags; patterns are globs on the name below `refs/tags/`.
    Tags,
}

/// Quoting applies to complete top-level substitutions, including blocks.
#[derive(Clone, Copy)]
pub enum Quote {
    Shell,
    Perl,
    Python,
    Tcl,
}

impl Quote {
    fn append(self, value: &[u8], output: &mut Vec<u8>) {
        let delimiter = if matches!(self, Self::Tcl) {
            b'"'
        } else {
            b'\''
        };
        output.push(delimiter);
        for &byte in value {
            match (self, byte) {
                (Self::Shell, b'\'' | b'!') => {
                    output.extend_from_slice(&[b'\'', b'\\', byte, b'\''])
                }
                (Self::Perl | Self::Python, b'\'' | b'\\')
                | (Self::Tcl, b'"' | b'\\' | b'$' | b'[' | b']' | b'{' | b'}') => {
                    output.extend_from_slice(&[b'\\', byte])
                }
                (Self::Python | Self::Tcl, b'\n') => output.extend_from_slice(b"\\n"),
                (Self::Tcl, b'\t') => output.extend_from_slice(b"\\t"),
                (Self::Tcl, b'\r') => output.extend_from_slice(b"\\r"),
                _ => output.push(byte),
            }
        }
        output.push(delimiter);
    }
}

/// Selection, ordering and presentation of a reference listing.
pub struct RefQuery<'a> {
    pub source: RefSource,
    pub patterns: &'a [Vec<u8>],
    pub include_root: bool,
    pub exclude: &'a [&'a BStr],
    pub start_after: Option<&'a [u8]>,
    pub quote: Option<Quote>,
    pub merged: &'a [&'a BStr],
    pub no_merged: &'a [&'a BStr],
    pub contains: &'a [&'a BStr],
    pub no_contains: &'a [&'a BStr],
    pub points_at: &'a [&'a BStr],
    pub ignore_case: bool,
    pub sort: &'a [SortKey],
    pub count: Option<usize>,
    pub format: &'a Format,
    /// Directory and `-c` overrides used to load the configuration stack.
    /// Without a directory only the repository configuration is read.
    pub config_directory: Option<&'a std::path::Path>,
    pub config_overrides: &'a [std::ffi::OsString],
}

struct Candidate<'a> {
    peeled: Option<ObjectId>,
    name: Cow<'a, [u8]>,
    /// Text substituted for every name atom (the detached HEAD row).
    label: Option<Box<[u8]>>,
    id: ObjectId,
}

impl Candidate<'_> {
    fn commit(
        &self,
        objects: &mut InspectionObjects,
        headers: &mut IdMap<(ObjectKind, u64)>,
    ) -> Result<Option<ObjectId>, Error> {
        let mut id = self.id;
        for _ in 0..64 {
            match cached_header(objects, headers, id)?.0 {
                ObjectKind::Commit => return Ok(Some(id)),
                ObjectKind::Tag => {
                    if id == self.id
                        && let Some(peeled) = self.peeled
                        && !objects.has_replacements()
                    {
                        id = peeled;
                    } else {
                        let (_, data) = objects.read(id)?;
                        id = object_link(&data, b"object ", id.kind())?;
                    }
                }
                _ => break,
            }
        }
        Ok(None)
    }
}

struct Loaded {
    kind: ObjectKind,
    data: Vec<u8>,
}

/// Formatted references in listing order, in one buffer.
#[derive(Default)]
pub struct RefRows {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl RefRows {
    /// Every row, each followed by a newline.
    pub fn as_lines(&self) -> &[u8] {
        &self.bytes
    }

    /// The rows without their line terminators.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let row = &self.bytes[start..end - 1];
            start = end;
            row
        })
    }
}

/// Per-listing state reused across rows.
struct Context<'r> {
    repo: &'r Repository,
    objects: Option<InspectionObjects>,
    no_table_replacements: bool,
    headers: IdMap<(ObjectKind, u64)>,
    peels: IdMap<ObjectId>,
    /// Every listed name in order, for shortening (empty when shortening uses
    /// point lookups against `refs` on a prefix/count-bounded listing).
    names: Vec<Cow<'r, [u8]>>,
    include_root: bool,
    strict: bool,
    /// Cached namespace existence (`refs/tags/`, `refs/heads/`, `refs/remotes/`)
    /// for bounded `%(refname:short)` disambiguation.
    ns_present: std::cell::Cell<[Option<bool>; 6]>,
    head: Option<Vec<u8>>,
    symrefs: BTreeMap<Vec<u8>, Vec<u8>>,
    refs: Option<&'r crate::store::refs::RefView<'r>>,
    abbreviations: Option<crate::log_show::Abbreviations>,
    trailer_config: trailers::Config,
    ahead_behind: HashMap<(ObjectId, ObjectId), (usize, usize)>,
    bases: HashMap<String, ObjectId>,
    worktrees: Option<HashMap<Vec<u8>, Vec<u8>>>,
    describe: crate::describe::DescribeCache,
    mailmap: Option<crate::mailmap::Mailmap>,
    /// The effective configuration, including global and override scopes.
    config: Config,
    tracking_config: OnceCell<HashMap<Vec<u8>, Config>>,
    tracking_ids: HashMap<Vec<u8>, Option<ObjectId>>,
}

const SHORTEN_RULES: [(&[u8], &[u8]); 6] = [
    (b"", b""),
    (b"refs/", b""),
    (b"refs/tags/", b""),
    (b"refs/heads/", b""),
    (b"refs/remotes/", b""),
    (b"refs/remotes/", b"/HEAD"),
];

/// Shorten `full` to the shortest unambiguous name among `names`, as
/// `refname:short` presents it. In strict mode every other rule must fail.
pub fn shorten(full: &[u8], names: &BTreeSet<Vec<u8>>, strict: bool) -> Vec<u8> {
    shorten_among(full, |name| names.contains(name), strict)
}

fn shorten_among(full: &[u8], listed: impl Fn(&[u8]) -> bool, strict: bool) -> Vec<u8> {
    let mut candidate = Vec::with_capacity(full.len() + b"refs/remotes//HEAD".len());
    for i in (1..SHORTEN_RULES.len()).rev() {
        let (prefix, suffix) = SHORTEN_RULES[i];
        let Some(short) = full
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
        else {
            continue;
        };
        if short.is_empty() {
            continue;
        }
        let limit = if strict { SHORTEN_RULES.len() } else { i };
        let ambiguous = (0..limit).filter(|&j| j != i).any(|j| {
            let (prefix, suffix) = SHORTEN_RULES[j];
            candidate.clear();
            candidate.extend_from_slice(prefix);
            candidate.extend_from_slice(short);
            candidate.extend_from_slice(suffix);
            candidate == b"HEAD" || listed(&candidate)
        });
        if !ambiguous {
            return short.to_vec();
        }
    }
    full.to_vec()
}

fn lstrip_slice(name: &[u8], count: usize) -> &[u8] {
    if count == 0 {
        return name;
    }
    let mut slashes = 0;
    for (index, &byte) in name.iter().enumerate() {
        if byte == b'/' {
            slashes += 1;
            if slashes == count {
                return &name[index + 1..];
            }
        }
    }
    b""
}

fn strip_components(name: &[u8], style: Name) -> Vec<u8> {
    let parts: Vec<&[u8]> = name.split(|&byte| byte == b'/').collect();
    let total = parts.len() as i64;
    let keep = |start: i64, end: i64| -> Vec<u8> {
        let start = start.clamp(0, total) as usize;
        let end = end.clamp(0, total) as usize;
        if start >= end {
            return Vec::new();
        }
        parts[start..end].join(&b'/')
    };
    match style {
        Name::Lstrip(count) if count >= 0 => keep(count, total),
        Name::Lstrip(count) => keep(total + count, total),
        Name::Rstrip(count) if count >= 0 => keep(0, total - count),
        Name::Rstrip(count) => keep(0, -count),
        Name::Full | Name::Short => name.to_vec(),
    }
}

/// Split a tag message into contents and an optional trailing signature.
fn split_signature(message: &[u8]) -> (&[u8], &[u8]) {
    const MARKERS: [&[u8]; 4] = [
        b"-----BEGIN PGP SIGNATURE-----",
        b"-----BEGIN PGP MESSAGE-----",
        b"-----BEGIN SSH SIGNATURE-----",
        b"-----BEGIN SIGNED MESSAGE-----",
    ];
    let mut offset = 0;
    let mut found = None;
    for line in message.split_inclusive(|&byte| byte == b'\n') {
        if MARKERS.iter().any(|marker| line.starts_with(marker)) {
            found = Some(offset);
        }
        offset += line.len();
    }
    match found {
        Some(at) => message.split_at(at),
        None => (message, &[]),
    }
}

/// The body after the subject paragraph and its following blank lines.
fn body(message: &[u8]) -> &[u8] {
    let mut rest = message;
    // Leading blank lines precede the subject.
    while let Some(line_end) = rest.iter().position(|&b| b == b'\n') {
        if rest[..line_end].trim_ascii().is_empty() {
            rest = &rest[line_end + 1..];
        } else {
            break;
        }
    }
    // Skip the subject paragraph.
    loop {
        let Some(line_end) = rest.iter().position(|&b| b == b'\n') else {
            return &[];
        };
        let line = &rest[..line_end];
        rest = &rest[line_end + 1..];
        if line.trim_ascii().is_empty() {
            break;
        }
    }
    while let Some(line_end) = rest.iter().position(|&b| b == b'\n') {
        if rest[..line_end].trim_ascii().is_empty() {
            rest = &rest[line_end + 1..];
        } else {
            break;
        }
    }
    rest
}

fn header<'a>(data: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    data.split(|&byte| byte == b'\n')
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(b" "))
}

/// The order of `strverscmp(3)`. Digits compare as numbers, except that a
/// run which starts with a zero compares as a fraction: 000, 00, 01, 010,
/// 09, 0, 1, 9, 10.
pub fn version_compare(left: &[u8], right: &[u8]) -> Ordering {
    let (lw, rw) = (left.as_chunks::<8>().0, right.as_chunks::<8>().0);
    let prefix = 8 * lw.iter().zip(rw).take_while(|(a, b)| a == b).count();
    let same = prefix
        + left[prefix..]
            .iter()
            .zip(&right[prefix..])
            .take_while(|(a, b)| a == b)
            .count();
    let run = |text: &[u8]| {
        text[same..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let (a, b) = (run(left), run(right));
    let bytes = left.get(same).cmp(&right.get(same));
    // The digits just before the difference belong to both runs.
    let before = left[..same]
        .iter()
        .rposition(|byte| !byte.is_ascii_digit())
        .map_or(0, |at| at + 1);
    let shared = &left[before..same];
    if a == 0 && b == 0 || (shared.is_empty() && (a == 0 || b == 0)) {
        return bytes;
    }
    if shared.first() == Some(&b'0') {
        if (a == 0) != (b == 0) && shared.iter().all(|&byte| byte == b'0') {
            // One more digit after nothing but zeros is a smaller fraction.
            return b.cmp(&a);
        }
        return if a == 0 || b == 0 { a.cmp(&b) } else { bytes };
    }
    if shared.is_empty() && (left[same] == b'0' || right[same] == b'0') {
        return bytes;
    }
    a.cmp(&b).then(bytes)
}

/// Matches a reference against a `for-each-ref` pattern: an exact name,
/// a prefix ending at a component boundary, or a glob.
/// A pattern names a directory of refs in its exact case, even if `fold` lets
/// whole names match in any case.
fn matches_full(pattern: &[u8], name: &[u8], fold: bool) -> bool {
    name == pattern
        || fold && name.eq_ignore_ascii_case(pattern)
        || name
            .strip_prefix(pattern)
            .is_some_and(|suffix| suffix.starts_with(b"/") || pattern.ends_with(b"/"))
        || (literal_prefix(pattern).len() < pattern.len() && wild(pattern, name, fold, true))
}

/// The part of a pattern before its first wildcard or escape. Every name it
/// matches starts with these bytes.
fn literal_prefix(pattern: &[u8]) -> &[u8] {
    let end = pattern
        .iter()
        .position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'));
    &pattern[..end.unwrap_or(pattern.len())]
}

struct Row<'a> {
    candidate: Candidate<'a>,
    keys: Vec<(Vec<u8>, Option<i128>)>,
}

impl Repository {
    /// Return deduplicated object IDs of all live references (plus `HEAD` when
    /// `include_head` is true) in first-seen order without materializing
    /// per-reference name strings.
    pub fn all_ref_tips(&self, include_head: bool) -> Result<Vec<ObjectId>, Error> {
        Ok(self
            .inner
            .all_ref_tips(include_head)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Format the exact tag bytes that passed verification, even if the
    /// caller supplied a raw object ID or a ref moved during verification.
    pub fn format_verified_tag(
        &self,
        format: &Format,
        name: &[u8],
        object: crate::signing::SignedObject,
    ) -> Result<Vec<u8>, Error> {
        let candidate = Candidate {
            peeled: None,
            name: Cow::Borrowed(name),
            label: None,
            id: object.id,
        };
        let header = (object.kind, object.data.len() as u64);
        let mut loaded = RowObjects {
            direct: Some(Loaded {
                kind: object.kind,
                data: object.data,
            }),
            peeled: None,
        };
        let mut context = Context {
            headers: IdMap::from_iter([(candidate.id, header)]),
            peels: IdMap::default(),
            repo: self,
            objects: Some(InspectionObjects::new(self, &self.common_anchor()?)?),
            no_table_replacements: false,
            names: Vec::new(),
            include_root: false,
            strict: true,
            ns_present: std::cell::Cell::new([None; 6]),
            head: None,
            symrefs: BTreeMap::new(),
            refs: None,
            abbreviations: None,
            trailer_config: trailers::Config::default(),
            ahead_behind: HashMap::new(),
            bases: HashMap::new(),
            worktrees: None,
            describe: crate::describe::DescribeCache::default(),
            mailmap: None,
            tracking_config: OnceCell::new(),
            tracking_ids: HashMap::new(),
            config: Config::from_entries(self.inner.config().entries().to_vec()),
        };
        let mut output = Vec::new();
        context.render(&format.nodes, &candidate, &mut loaded, &mut output)?;
        Ok(output)
    }

    fn ref_candidates<'r>(
        &self,
        query: &RefQuery<'_>,
        references: Vec<Listed<'r>>,
    ) -> Result<Vec<Candidate<'r>>, Error> {
        let mut budget = crate::store::glob::budget();
        let mut charge = |name: &[u8], pattern: &[u8]| {
            budget = budget
                .checked_sub((name.len() + 1).saturating_mul(pattern.len()))
                .ok_or(Error::UnsupportedCapability("reference pattern work limit"))?;
            Ok::<_, Error>(())
        };
        let mut result = Vec::with_capacity(references.len());
        if let RefSource::Branches { locals: true, .. } = query.source
            && let (None, Some(head)) = self.inner.head_reference()?
        {
            let matched = query.patterns.is_empty()
                || query
                    .patterns
                    .iter()
                    .any(|pattern| wild(pattern, b"HEAD", query.ignore_case, false));
            if matched {
                result.push(Candidate {
                    peeled: None,
                    name: Cow::Borrowed(b"HEAD"),
                    label: Some(self.detached_branch_label(head.into())?.into()),
                    id: head.into(),
                });
            }
        }
        'refs: for reference in references {
            let name = &reference.name;
            if query
                .start_after
                .is_some_and(|after| name.as_ref() <= after)
            {
                continue;
            }
            for pattern in query.exclude {
                charge(name, pattern)?;
                if matches_full(pattern, name, query.ignore_case) {
                    continue 'refs;
                }
            }
            let matched = match query.source {
                RefSource::All => {
                    let mut matched = query.patterns.is_empty();
                    for pattern in query.patterns {
                        charge(name, pattern)?;
                        if matches_full(pattern, name, query.ignore_case) {
                            matched = true;
                            break;
                        }
                    }
                    matched
                }
                RefSource::Branches { locals, remotes } => {
                    let short = if locals {
                        name.strip_prefix(b"refs/heads/")
                    } else {
                        None
                    }
                    .or_else(|| {
                        if remotes {
                            name.strip_prefix(b"refs/remotes/")
                        } else {
                            None
                        }
                    });
                    match short {
                        None => false,
                        Some(short) => {
                            let mut matched = query.patterns.is_empty();
                            for pattern in query.patterns {
                                charge(short, pattern)?;
                                if wild(pattern, short, query.ignore_case, false) {
                                    matched = true;
                                    break;
                                }
                            }
                            matched
                        }
                    }
                }
                RefSource::Tags => match name.strip_prefix(b"refs/tags/") {
                    None => false,
                    Some(short) => {
                        let mut matched = query.patterns.is_empty();
                        for pattern in query.patterns {
                            charge(short, pattern)?;
                            if wild(pattern, short, query.ignore_case, false) {
                                matched = true;
                                break;
                            }
                        }
                        matched
                    }
                },
            };
            if matched {
                result.push(Candidate {
                    peeled: reference.peeled.map(Into::into),
                    name: reference.name,
                    label: None,
                    id: reference.oid.into(),
                });
            }
        }
        Ok(result)
    }

    /// Fast single-pass listing for plain `branch`, `branch -a`, and `branch -r`
    /// without color, verbose, filters, format, or sort overrides.
    ///
    /// Returns `Ok(true)` after appending formatted lines to `out`, or `Ok(false)`
    /// (leaving `out` untouched) when detached HEAD or linked worktrees require
    /// the full `list_branches` path.
    pub fn fast_branch_listing(
        &self,
        locals: bool,
        remotes: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        use crate::store::refs::RefView;

        let mut prefixes = Vec::with_capacity(2);
        if locals {
            prefixes.push(b"refs/heads/".to_vec());
        }
        if remotes {
            prefixes.push(b"refs/remotes/".to_vec());
        }
        if prefixes.is_empty() {
            return Ok(true);
        }
        let view = RefView::open_for(&self.inner, Some(prefixes))?;
        let head = if locals {
            if let Some(branch) = self.inner.fast_head_symbolic()? {
                Some(branch)
            } else if self.inner.transport_reftable()?.is_some() {
                let (head, _) = self.inner.head_in(&view)?;
                match head {
                    Some(branch) => Some(branch),
                    None => return Ok(false),
                }
            } else {
                return Ok(false);
            }
        } else {
            None
        };
        if locals && self.inner.shared().lstat(b"worktrees")?.is_some() {
            // Linked worktrees may mark branches with `+ ` via worktree HEADs.
            return Ok(false);
        }
        let mut symrefs = BTreeMap::new();
        let listed = view.list_strict(false, Some(&mut symrefs))?;
        let resolve_symref = |start: &[u8]| -> Vec<u8> {
            let mut cur = start;
            for _ in 0..32 {
                if let Some(next) = symrefs.get(cur) {
                    cur = next.as_slice();
                } else if (locals && cur.starts_with(b"refs/heads/"))
                    || (remotes && cur.starts_with(b"refs/remotes/"))
                {
                    return cur.to_vec();
                } else {
                    return view.referent(cur);
                }
            }
            view.referent(start)
        };
        let head = match head {
            Some(branch) if symrefs.contains_key(&branch) => Some(resolve_symref(&branch)),
            other => other,
        };
        fn short_target(full: &[u8]) -> &[u8] {
            [b"refs/heads/".as_slice(), b"refs/remotes/", b"refs/tags/"]
                .into_iter()
                .find_map(|prefix| full.strip_prefix(prefix))
                .unwrap_or(full)
        }
        out.reserve(listed.len().saturating_mul(32));
        for row in listed {
            let full = row.name.as_ref();
            let display = if let Some(short) = full.strip_prefix(b"refs/heads/") {
                if !locals {
                    continue;
                }
                short
            } else if let Some(short) = full.strip_prefix(b"refs/remotes/") {
                if !remotes {
                    continue;
                }
                if locals {
                    &full[b"refs/".len()..]
                } else {
                    short
                }
            } else {
                continue;
            };
            let current = locals && head.as_deref() == Some(full);
            out.extend_from_slice(if current { b"* " } else { b"  " });
            out.extend_from_slice(display);
            if let Some(target) = symrefs.get(full) {
                let end = resolve_symref(target);
                out.extend_from_slice(b" -> ");
                out.extend_from_slice(short_target(&end));
            }
            out.push(b'\n');
        }
        Ok(true)
    }

    /// Fast single-pass listing for patternless `tag --sort=<key>` when `<key>`
    /// sorts purely on refname (e.g. `-v:refname`, `v:refname`, `-refname`,
    /// `refname`). Avoids `Format::parse`, `Context` maps, and `RefRows.ends`.
    /// Returns `Ok(false)` (leaving `out` untouched) for any other sort key.
    pub fn fast_tag_list_sorted(
        &self,
        sort_specs: &[String],
        ignore_case: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        use crate::store::refs::RefView;

        let parsed = sort_specs
            .iter()
            .map(|key| SortKey::parse(key))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let direct = match parsed.as_slice() {
            [] => (0usize, false, false),
            [key] if !key.atom.deref => match key.atom.field {
                Field::RefName(Name::Full) => (0usize, key.version, key.descending),
                Field::RefName(Name::Lstrip(n)) if n >= 0 => {
                    (n as usize, key.version, key.descending)
                }
                _ => return Ok(false),
            },
            _ => return Ok(false),
        };
        let (strip, version, descending) = direct;
        let compare_text = |left: &[u8], right: &[u8]| {
            if ignore_case {
                left.iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(right.iter().map(u8::to_ascii_lowercase))
            } else {
                left.cmp(right)
            }
        };
        #[inline]
        fn slice_for(name: &[u8], strip: usize) -> &[u8] {
            if strip == 0 {
                name
            } else if strip == 2 && name.starts_with(b"refs/tags/") {
                &name[10..]
            } else {
                lstrip_slice(name, strip)
            }
        }
        // Zero-per-tag-allocation fast path when all tags live in sorted
        // `packed-refs` and `refs/tags/` has no loose entries: slice tag names
        // directly from the single `packed-refs` range buffer without building
        // `Vec<Reference>` or decoding every 40/64-byte hex OID.
        if let Some(raw) = self.inner.packed_only_prefix_bytes(b"refs/tags/")? {
            use bstr::ByteSlice;
            let digits = self.object_hash().byte_len() * 2;
            let mut tags: Vec<&[u8]> = Vec::with_capacity(raw.len() / (digits + 24));
            let mut valid = true;
            let mut pos = 0usize;
            while pos < raw.len() {
                let end = raw[pos..].find_byte(b'\n').map_or(raw.len(), |n| pos + n);
                let mut line = &raw[pos..end];
                if let Some(stripped) = line.strip_suffix(b"\r") {
                    line = stripped;
                }
                pos = (end + 1).min(raw.len());
                if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
                    continue;
                }
                if line.len() <= digits + 1
                    || line[digits] != b' '
                    || !line[..digits].iter().all(u8::is_ascii_hexdigit)
                {
                    valid = false;
                    break;
                }
                let full = &line[digits + 1..];
                if !full.starts_with(b"refs/tags/")
                    || crate::store::refs::validate_name(full).is_err()
                {
                    valid = false;
                    break;
                }
                tags.push(full);
            }
            if valid {
                if !parsed.is_empty() || ignore_case {
                    // `packed-refs` is already sorted ascending; reversing
                    // before descending sort exposes long natural runs so
                    // adaptive merge sort (`sort_by`) finishes in ~O(N) compares.
                    if descending {
                        tags.reverse();
                    }
                    // Since every tag shares the 10-byte `refs/tags/` prefix
                    // (ending in non-digit '/'), stripping it for `strip == 0`
                    // or `strip == 2` preserves exact `version_compare` and
                    // lexicographic order while skipping 10 bytes per compare.
                    if strip == 0 || strip == 2 {
                        tags.sort_by(|left, right| {
                            let (a, b) = (&left[10..], &right[10..]);
                            let order = if version {
                                version_compare(a, b)
                            } else {
                                compare_text(a, b)
                            };
                            if order != Ordering::Equal {
                                return if descending { order.reverse() } else { order };
                            }
                            compare_text(a, b).then_with(|| a.cmp(b))
                        });
                    } else {
                        tags.sort_by(|left, right| {
                            let (a, b) = (slice_for(left, strip), slice_for(right, strip));
                            let order = if version {
                                version_compare(a, b)
                            } else {
                                compare_text(a, b)
                            };
                            if order != Ordering::Equal {
                                return if descending { order.reverse() } else { order };
                            }
                            compare_text(left, right).then_with(|| left.cmp(right))
                        });
                    }
                }
                out.reserve(tags.len().saturating_mul(24));
                for full in tags {
                    out.extend_from_slice(&full[b"refs/tags/".len()..]);
                    out.push(b'\n');
                }
                return Ok(true);
            }
        }
        let refs = RefView::open_for(&self.inner, Some(vec![b"refs/tags/".to_vec()]))?;
        let mut listed = refs.list_strict(false, None)?;
        listed.retain(|row| row.name.starts_with(b"refs/tags/"));
        if !parsed.is_empty() || ignore_case {
            listed.sort_unstable_by(|left, right| {
                let (a, b) = (slice_for(&left.name, strip), slice_for(&right.name, strip));
                let order = if version {
                    version_compare(a, b)
                } else {
                    compare_text(a, b)
                };
                if order != Ordering::Equal {
                    return if descending { order.reverse() } else { order };
                }
                compare_text(&left.name, &right.name).then_with(|| left.name.cmp(&right.name))
            });
        }
        out.reserve(listed.len().saturating_mul(24));
        for row in listed {
            out.extend_from_slice(&row.name[b"refs/tags/".len()..]);
            out.push(b'\n');
        }
        Ok(true)
    }

    /// Resolve `ObjectKind` for a sorted, deduplicated slice of OIDs using
    /// targeted `pread64` interpolation search over pack `.idx` files,
    /// coalesced 4 KiB `off32` reads, and coalesced 4 KiB `.pack` 1-byte
    /// header reads (zero multi-megabyte `.idx` copies, zero zlib inflation,
    /// zero thread spawn). Returns any unresolved OIDs so the caller falls
    /// back cleanly to `batch_headers`.
    #[cfg(unix)]
    fn resolve_packed_kinds_mmap(
        &self,
        ids: Vec<ObjectId>,
        headers: &mut IdMap<(ObjectKind, u64)>,
    ) -> Result<Vec<ObjectId>, Error> {
        use std::os::unix::fs::FileExt;

        let common = self.common_anchor()?;
        if common.lstat(b"objects/info/alternates")?.is_some() {
            return Ok(ids);
        }
        let Ok(objects) = common.sub(b"objects") else {
            return Ok(ids);
        };
        let mut loose_shards = [0u64; 4];
        if let Ok(entries) = objects.read_dir_types(b"") {
            for (name, _) in entries {
                if name.len() == 2
                    && name.iter().all(u8::is_ascii_hexdigit)
                    && let Ok(hex) = std::str::from_utf8(&name)
                    && let Ok(idx) = u8::from_str_radix(hex, 16)
                {
                    loose_shards[usize::from(idx / 64)] |= 1u64 << (idx % 64);
                }
            }
        } else {
            return Ok(ids);
        }
        let Ok(pack_dir) = objects.sub(b"pack") else {
            return Ok(ids);
        };
        let Ok(pack_entries) = pack_dir.read_dir_types(b"") else {
            return Ok(ids);
        };
        let mut idx_names: Vec<Vec<u8>> = pack_entries
            .into_iter()
            .filter_map(|(name, _)| name.ends_with(b".idx").then_some(name))
            .collect();
        if idx_names.is_empty() || idx_names.len() > 16 {
            return Ok(ids);
        }
        idx_names.sort();

        let hash = self.object_hash();
        let oid_len = hash.byte_len();
        let mut remaining = Vec::new();
        let mut candidates = Vec::with_capacity(ids.len());
        for id in ids {
            if id.is_empty_tree() {
                headers.insert(id, (ObjectKind::Tree, 0));
                continue;
            }
            let first = id.as_bytes()[0];
            if (loose_shards[usize::from(first / 64)] & (1u64 << (first % 64))) != 0 {
                remaining.push(id);
            } else {
                candidates.push(id);
            }
        }
        if candidates.is_empty() {
            return Ok(remaining);
        }

        const BUCKET_BUF_CAP: usize = 64 * 1024;
        const PROBE_WIN: usize = 2048;
        const OFF32_WIN: usize = 16 * 1024;
        const PACK_WIN: usize = 8 * 1024;
        let max_oids_probe = (PROBE_WIN / oid_len).max(1);
        let max_off32_win = OFF32_WIN / 4;
        let mut win_buf = vec![0u8; BUCKET_BUF_CAP];
        let mut idx_hdr = [0u8; 8 + 256 * 4];

        for idx_name in idx_names {
            if candidates.is_empty() {
                break;
            }
            let Ok((idx_file, idx_meta)) = pack_dir.open_read(&idx_name) else {
                continue;
            };
            let idx_len = idx_meta.len;
            if idx_len < (idx_hdr.len() + 2 * oid_len) as u64 {
                continue;
            }
            if idx_file.read_at(&mut idx_hdr, 0).ok() != Some(idx_hdr.len())
                || &idx_hdr[..8] != b"\xfftOc\x00\x00\x00\x02"
            {
                continue;
            }
            let fanout = |b: usize| -> usize {
                let at = 8 + b * 4;
                u32::from_be_bytes([
                    idx_hdr[at],
                    idx_hdr[at + 1],
                    idx_hdr[at + 2],
                    idx_hdr[at + 3],
                ]) as usize
            };
            let total = fanout(255);
            if total == 0 {
                continue;
            }
            let oids_start = idx_hdr.len() as u64;
            let Some(crc_start) = (total as u64)
                .checked_mul(oid_len as u64)
                .and_then(|n| oids_start.checked_add(n))
            else {
                continue;
            };
            let Some(off32_start) = (total as u64)
                .checked_mul(4)
                .and_then(|n| crc_start.checked_add(n))
            else {
                continue;
            };
            let Some(off64_start) = (total as u64)
                .checked_mul(4)
                .and_then(|n| off32_start.checked_add(n))
            else {
                continue;
            };
            let Some(trailer_start) = idx_len.checked_sub((2 * oid_len) as u64) else {
                continue;
            };
            if off64_start > trailer_start {
                continue;
            }

            // Phase 1: Locate sorted OIDs in `OIDL` grouped by first-byte
            // fanout bucket. When a bucket has >= 2 queries and fits in 64 KiB,
            // read the entire bucket in ONE `pread64`; otherwise use a cached
            // 4 KiB interpolation window.
            let mut located_pos: Vec<(usize, ObjectId)> = Vec::new();
            let mut next_candidates: Vec<ObjectId> = Vec::new();
            let mut ci = 0usize;
            while ci < candidates.len() {
                let b0 = usize::from(candidates[ci].as_bytes()[0]);
                let mut cj = ci + 1;
                while cj < candidates.len() && usize::from(candidates[cj].as_bytes()[0]) == b0 {
                    cj += 1;
                }
                let group = &candidates[ci..cj];
                ci = cj;
                let bucket_lo = if b0 == 0 { 0 } else { fanout(b0 - 1) };
                let bucket_hi = fanout(b0);
                if bucket_lo >= bucket_hi || bucket_hi > total {
                    next_candidates.extend_from_slice(group);
                    continue;
                }
                let bucket_count = bucket_hi - bucket_lo;
                let bucket_bytes = bucket_count.saturating_mul(oid_len);
                // Read the whole fanout bucket only when it copies no more
                // bytes than individual 2 KiB probes (dense repos like
                // `gitoxide`); on sparse repos (`git`, `linux`) use 2 KiB
                // interpolation probes to avoid copying megabytes of `OIDL`.
                if (group.len() >= 2
                    && bucket_bytes <= BUCKET_BUF_CAP
                    && bucket_bytes <= group.len().saturating_mul(2048))
                    || bucket_bytes <= PROBE_WIN
                {
                    let file_off = oids_start + (bucket_lo as u64) * (oid_len as u64);
                    if idx_file
                        .read_at(&mut win_buf[..bucket_bytes], file_off)
                        .ok()
                        != Some(bucket_bytes)
                    {
                        next_candidates.extend_from_slice(group);
                        continue;
                    }
                    let mut search_lo = 0usize;
                    for &id in group {
                        let target = id.as_bytes();
                        let mut a = search_lo;
                        let mut b = bucket_count;
                        let mut hit = None;
                        while a < b {
                            let mid = a + (b - a) / 2;
                            let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
                            match cand.cmp(target) {
                                Ordering::Less => a = mid + 1,
                                Ordering::Greater => b = mid,
                                Ordering::Equal => {
                                    hit = Some(mid);
                                    break;
                                }
                            }
                        }
                        if let Some(rel) = hit {
                            located_pos.push((bucket_lo + rel, id));
                            search_lo = rel + 1;
                        } else {
                            next_candidates.push(id);
                            search_lo = a;
                        }
                    }
                    continue;
                }
                let mut cached_lo = 0usize;
                let mut cached_count = 0usize;
                for &id in group {
                    let target = id.as_bytes();
                    let mut lo = bucket_lo;
                    let mut hi = bucket_hi;
                    let mut hit = None;
                    if cached_count > 0 && cached_lo >= lo && cached_lo + cached_count <= hi {
                        let first_c = &win_buf[..oid_len];
                        let last_c = &win_buf[(cached_count - 1) * oid_len..cached_count * oid_len];
                        if target >= first_c && target <= last_c {
                            let mut a = 0usize;
                            let mut b = cached_count;
                            while a < b {
                                let mid = a + (b - a) / 2;
                                let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
                                match cand.cmp(target) {
                                    Ordering::Less => a = mid + 1,
                                    Ordering::Greater => b = mid,
                                    Ordering::Equal => {
                                        hit = Some(cached_lo + mid);
                                        break;
                                    }
                                }
                            }
                            if let Some(pos) = hit {
                                located_pos.push((pos, id));
                            } else {
                                next_candidates.push(id);
                            }
                            continue;
                        } else if target > last_c {
                            lo = cached_lo + cached_count;
                        }
                    }
                    let mut first_probe = true;
                    while lo < hi {
                        let count = hi - lo;
                        let (win_lo, win_count) = if count <= max_oids_probe {
                            (lo, count)
                        } else if first_probe {
                            first_probe = false;
                            let key = u64::from(u16::from_be_bytes([target[1], target[2]]));
                            let est =
                                bucket_lo + (((bucket_hi - bucket_lo) as u64 * key) >> 16) as usize;
                            let half = max_oids_probe / 2;
                            let start = est.saturating_sub(half).max(lo).min(hi - max_oids_probe);
                            (start, max_oids_probe)
                        } else {
                            let mid = lo + count / 2;
                            let half = max_oids_probe / 2;
                            let start = mid.saturating_sub(half).max(lo).min(hi - max_oids_probe);
                            (start, max_oids_probe)
                        };
                        let byte_len = win_count * oid_len;
                        let file_off = oids_start + (win_lo as u64) * (oid_len as u64);
                        if idx_file.read_at(&mut win_buf[..byte_len], file_off).ok()
                            != Some(byte_len)
                        {
                            cached_count = 0;
                            break;
                        }
                        cached_lo = win_lo;
                        cached_count = win_count;
                        let first_c = &win_buf[..oid_len];
                        let last_c = &win_buf[(win_count - 1) * oid_len..byte_len];
                        if target < first_c {
                            hi = win_lo;
                            continue;
                        }
                        if target > last_c {
                            lo = win_lo + win_count;
                            continue;
                        }
                        let mut a = 0usize;
                        let mut b = win_count;
                        while a < b {
                            let mid = a + (b - a) / 2;
                            let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
                            match cand.cmp(target) {
                                Ordering::Less => a = mid + 1,
                                Ordering::Greater => b = mid,
                                Ordering::Equal => {
                                    hit = Some(win_lo + mid);
                                    break;
                                }
                            }
                        }
                        break;
                    }
                    if let Some(pos) = hit {
                        located_pos.push((pos, id));
                    } else {
                        next_candidates.push(id);
                    }
                }
            }
            candidates = next_candidates;
            if located_pos.is_empty() {
                continue;
            }

            // Phase 2: Coalesced 32 KiB reads of the 32-bit offset table in
            // ascending `pos` order (already sorted since `ids` is sorted!).
            let mut found: Vec<(u64, ObjectId)> = Vec::with_capacity(located_pos.len());
            let mut i = 0usize;
            while i < located_pos.len() {
                let start_pos = located_pos[i].0;
                let mut end_i = i + 1;
                while end_i < located_pos.len()
                    && (located_pos[end_i].0 - start_pos + 1) <= max_off32_win
                {
                    end_i += 1;
                }
                let span_entries = located_pos[end_i - 1].0 - start_pos + 1;
                let span_bytes = span_entries * 4;
                let file_off = off32_start + (start_pos as u64) * 4;
                if idx_file.read_at(&mut win_buf[..span_bytes], file_off).ok() != Some(span_bytes) {
                    remaining.extend(located_pos[i..end_i].iter().map(|&(_, id)| id));
                    i = end_i;
                    continue;
                }
                for &(pos, id) in &located_pos[i..end_i] {
                    let rel = (pos - start_pos) * 4;
                    let raw_off = u32::from_be_bytes([
                        win_buf[rel],
                        win_buf[rel + 1],
                        win_buf[rel + 2],
                        win_buf[rel + 3],
                    ]);
                    if (raw_off & 0x8000_0000) == 0 {
                        found.push((u64::from(raw_off), id));
                    } else {
                        let l_idx = u64::from(raw_off & 0x7fff_ffff);
                        let Some(l_off) = l_idx
                            .checked_mul(8)
                            .and_then(|o| off64_start.checked_add(o))
                        else {
                            remaining.push(id);
                            continue;
                        };
                        if l_off.saturating_add(8) > trailer_start {
                            remaining.push(id);
                            continue;
                        }
                        let mut b8 = [0u8; 8];
                        if idx_file.read_at(&mut b8, l_off).ok() == Some(8) {
                            found.push((u64::from_be_bytes(b8), id));
                        } else {
                            remaining.push(id);
                        }
                    }
                }
                i = end_i;
            }
            if found.is_empty() {
                continue;
            }

            // Phase 3: Coalesced 8 KiB reads of 1-byte pack object headers in
            // ascending pack-offset order.
            let mut pack_name = idx_name[..idx_name.len() - 4].to_vec();
            pack_name.extend_from_slice(b".pack");
            let Ok((pack_file, pack_meta)) = pack_dir.open_read(&pack_name) else {
                remaining.extend(found.into_iter().map(|(_, id)| id));
                continue;
            };
            if pack_meta.len < 12 + oid_len as u64 {
                remaining.extend(found.into_iter().map(|(_, id)| id));
                continue;
            }
            let mut hdr = [0u8; 12];
            let mut idx_pack_checksum = [0u8; 32];
            let mut pack_checksum = [0u8; 32];
            if pack_file.read_at(&mut hdr, 0).ok() != Some(12)
                || &hdr[..4] != b"PACK"
                || u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) != 2
                || u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize != total
                || idx_file
                    .read_at(&mut idx_pack_checksum[..oid_len], trailer_start)
                    .ok()
                    != Some(oid_len)
                || pack_file
                    .read_at(
                        &mut pack_checksum[..oid_len],
                        pack_meta.len - oid_len as u64,
                    )
                    .ok()
                    != Some(oid_len)
                || idx_pack_checksum[..oid_len] != pack_checksum[..oid_len]
            {
                remaining.extend(found.into_iter().map(|(_, id)| id));
                continue;
            }
            let pack_end = pack_meta.len - oid_len as u64;
            found.sort_unstable_by_key(|&(off, _)| off);
            let mut j = 0usize;
            while j < found.len() {
                let start = found[j].0;
                if start < 12 || start >= pack_end {
                    remaining.push(found[j].1);
                    j += 1;
                    continue;
                }
                let mut end_j = j + 1;
                while end_j < found.len()
                    && found[end_j].0 < pack_end
                    && found[end_j].0.saturating_sub(start) < PACK_WIN as u64
                {
                    end_j += 1;
                }
                let span = (found[end_j - 1].0 - start + 1) as usize;
                let Ok(read_n) = pack_file.read_at(&mut win_buf[..span], start) else {
                    for &(_, id) in &found[j..end_j] {
                        remaining.push(id);
                    }
                    j = end_j;
                    continue;
                };
                for &(off, id) in &found[j..end_j] {
                    let rel = (off - start) as usize;
                    if rel >= read_n {
                        remaining.push(id);
                        continue;
                    }
                    match (win_buf[rel] >> 4) & 7 {
                        1 => {
                            headers.insert(id, (ObjectKind::Commit, 0));
                        }
                        2 => {
                            headers.insert(id, (ObjectKind::Tree, 0));
                        }
                        3 => {
                            headers.insert(id, (ObjectKind::Blob, 0));
                        }
                        4 => {
                            headers.insert(id, (ObjectKind::Tag, 0));
                        }
                        _ => remaining.push(id),
                    }
                }
                j = end_j;
            }
        }
        remaining.extend(candidates);
        remaining.sort_unstable();
        Ok(remaining)
    }

    /// Select, filter, sort and render references. Each returned row is the
    /// formatted text without a line terminator.
    pub fn ref_rows(&self, query: &RefQuery<'_>) -> Result<Vec<Vec<u8>>, Error> {
        let rows = self.ref_rows_with_warnings(query, &mut Vec::new())?;
        Ok(rows.iter().map(<[u8]>::to_vec).collect())
    }

    /// List readable names even when a loose sibling is malformed. Retain
    /// strict enumeration for mutation callers and propagate I/O failures.
    pub fn ref_rows_with_warnings(
        &self,
        query: &RefQuery<'_>,
        warnings: &mut Vec<RefWarning>,
    ) -> Result<RefRows, Error> {
        use crate::store::{
            Error as StoreError,
            refs::{RefDefect, RefView},
        };
        // Only shortening needs all names, and only tracking needs the
        // original ref snapshot while rendering.
        let uses = |needs: fn(&Field) -> bool| {
            query.sort.iter().any(|key| needs(&key.atom.field))
                || query.format.nodes.iter().any(|node| node.uses(needs))
        };
        let uses_atom = |needs: fn(&Atom) -> bool| {
            query.sort.iter().any(|key| needs(&key.atom))
                || query.format.nodes.iter().any(|node| node.uses_atom(needs))
        };
        let tracking = uses(|f| matches!(f, Field::Upstream(_) | Field::Push(_)));
        let shortens = uses(|f| {
            matches!(
                f,
                Field::RefName(Name::Short)
                    | Field::Symref(Name::Short)
                    | Field::Upstream(Tracking::Name(Name::Short))
                    | Field::Push(Tracking::Name(Name::Short))
            )
        });
        let uses_symref = uses(|f| matches!(f, Field::Symref(_)));
        let uses_head = uses(|f| matches!(f, Field::Head));
        let uses_trailers = uses(|f| matches!(f, Field::Trailers(_)));
        let uses_mailmap = uses(|f| {
            matches!(
                f,
                Field::Person(
                    _,
                    PersonPart::Name { mailmap: true } | PersonPart::Email { mailmap: true, .. }
                )
            )
        });
        let needs_config = shortens || tracking || uses_mailmap;
        let filtering = !(query.merged.is_empty()
            && query.no_merged.is_empty()
            && query.contains.is_empty()
            && query.no_contains.is_empty());
        let needs_eager_objects = !query.points_at.is_empty()
            || filtering
            || uses_atom(|atom| {
                !matches!(
                    atom.field,
                    Field::RefName(_)
                        | Field::Symref(_)
                        | Field::Head
                        | Field::WorktreePath
                        | Field::Color
                        | Field::ObjectName(Abbrev::Full)
                        | Field::Upstream(
                            Tracking::Name(_) | Tracking::RemoteName | Tracking::RemoteRef
                        )
                        | Field::Push(
                            Tracking::Name(_) | Tracking::RemoteName | Tracking::RemoteRef
                        )
                )
            });
        let needs_objects = needs_eager_objects || uses_atom(|atom| atom.deref);
        // Patterns and ref source bound the names worth reading from sorted
        // packed-refs or reftable storage. Even when `%(refname:short)` is
        // requested, bounded/prefixed listings can stay narrow and resolve the
        // <=5 DWIM disambiguation probes via point lookups on `RefView`.
        let prefixes = match query.source {
            RefSource::All => (!query.patterns.is_empty() && !query.ignore_case).then(|| {
                query
                    .patterns
                    .iter()
                    .map(|pattern| literal_prefix(pattern).to_vec())
                    .collect()
            }),
            RefSource::Tags => Some(if !query.patterns.is_empty() && !query.ignore_case {
                query
                    .patterns
                    .iter()
                    .map(|pattern| [b"refs/tags/".as_slice(), literal_prefix(pattern)].concat())
                    .collect()
            } else {
                vec![b"refs/tags/".to_vec()]
            }),
            RefSource::Branches { locals, remotes } => {
                let mut list = Vec::new();
                let bases: [&[u8]; 2] = [b"refs/heads/", b"refs/remotes/"];
                for (enabled, base) in [(locals, bases[0]), (remotes, bases[1])] {
                    if !enabled {
                        continue;
                    }
                    if !query.patterns.is_empty() && !query.ignore_case {
                        for pattern in query.patterns {
                            list.push([base, literal_prefix(pattern)].concat());
                        }
                    } else {
                        list.push(base.to_vec());
                    }
                }
                Some(list)
            }
        };
        let ordered = matches!(
            query.sort,
            [] | [SortKey {
                atom: Atom {
                    field: Field::RefName(Name::Full),
                    deref: false,
                    ..
                },
                descending: false,
                version: false,
            }]
        );
        let exact_prefix_patterns = match query.source {
            RefSource::All => {
                query.patterns.is_empty()
                    || (query.patterns.len() == 1 && {
                        let pat = &query.patterns[0];
                        pat.ends_with(b"/")
                            && !pat.iter().any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
                    })
            }
            RefSource::Tags => query.patterns.is_empty(),
            RefSource::Branches { locals, remotes } => {
                query.patterns.is_empty() && (locals ^ remotes)
            }
        };
        let limit = query.count.filter(|&n| {
            n > 0
                && ordered
                && exact_prefix_patterns
                && !query.ignore_case
                && !query.include_root
                && query.exclude.is_empty()
                && query.start_after.is_none()
                && query.points_at.is_empty()
                && query.contains.is_empty()
                && query.no_contains.is_empty()
                && query.merged.is_empty()
                && query.no_merged.is_empty()
        });
        let full_namespace = prefixes.is_none() && limit.is_none();
        let refs = RefView::open_limited(&self.inner, prefixes, limit)?;
        let mut symrefs = BTreeMap::new();
        let references = if matches!(query.source, RefSource::All) {
            let (listed, defects) = refs.list(query.include_root, &mut symrefs)?;
            for (name, defect) in defects {
                match defect {
                    RefDefect::BadName => warnings.push(RefWarning::BadName(name)),
                    RefDefect::BadContent(StoreError::RefCycle) => {}
                    RefDefect::BadContent(
                        StoreError::Kernel(_)
                        | StoreError::InvalidRef(_)
                        | StoreError::Malformed(_),
                    ) => warnings.push(RefWarning::Broken(name)),
                    RefDefect::BadContent(error) => return Err(error.into()),
                }
            }
            listed
        } else {
            refs.list_strict(false, uses_symref.then_some(&mut symrefs))?
        };
        let names = if shortens && full_namespace {
            references.iter().map(|row| row.name.clone()).collect()
        } else {
            Vec::new()
        };
        let mut candidates = self.ref_candidates(query, references)?;
        let need_check_replacements =
            needs_objects && (!candidates.is_empty() || !query.points_at.is_empty() || filtering);
        let no_table_replacements = if need_check_replacements {
            refs.no_table_replacements()?
        } else {
            false
        };
        let need_open_objects = !query.points_at.is_empty()
            || filtering
            || (needs_eager_objects && !candidates.is_empty());
        let mut objects = if need_open_objects {
            let common = self.common_anchor()?;
            let open = || InspectionObjects::new(self, &common);
            Some(if no_table_replacements {
                crate::replace::without_objects(open)?
            } else {
                open()?
            })
        } else {
            None
        };
        let mut headers = IdMap::default();
        let hash = self.object_hash();

        if !query.points_at.is_empty() {
            let objs = objects
                .as_mut()
                .ok_or_else(|| Error::Other("object store unavailable".into()))?;
            let targets = query
                .points_at
                .iter()
                .map(|revision| self.resolve(revision))
                .collect::<Result<HashSet<_>, _>>()?;
            let no_replacements = !objs.has_replacements();
            let mut kept = Vec::with_capacity(candidates.len());
            for candidate in candidates {
                let mut id = candidate.id;
                let mut hit = targets.contains(&id)
                    || (no_replacements
                        && candidate
                            .peeled
                            .is_some_and(|peeled| targets.contains(&peeled)));
                for _ in 0..64 {
                    if hit {
                        break;
                    }
                    if cached_header(objs, &mut headers, id)?.0 != ObjectKind::Tag {
                        break;
                    }
                    // --points-at also matches intermediate tags.
                    let (_, data) = objs.read(id)?;
                    id = object_link(&data, b"object ", hash)?;
                    hit = targets.contains(&id);
                }
                if hit {
                    kept.push(candidate);
                }
            }
            candidates = kept;
        }

        if filtering {
            let objs = objects
                .as_mut()
                .ok_or_else(|| Error::Other("object store unavailable".into()))?;
            // Two names of the same annotated tag share the whole peel,
            // including the non-commit result. Keep names in listing order.
            let mut commits = IdMap::default();
            let mut peeled = Vec::with_capacity(candidates.len());
            for candidate in candidates {
                let commit = match commits.entry(candidate.id) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        *entry.insert(candidate.commit(objs, &mut headers)?)
                    }
                };
                if let Some(commit) = commit {
                    peeled.push((candidate, commit));
                }
            }
            let tips: Vec<_> = peeled.iter().map(|(_, commit)| *commit).collect();
            let matching = self.matching_ref_tips(
                &tips,
                objs,
                [
                    query.merged,
                    query.no_merged,
                    query.contains,
                    query.no_contains,
                ],
            )?;
            candidates = peeled
                .into_iter()
                .filter(|(_, commit)| matching.contains(commit))
                .map(|(candidate, _)| candidate)
                .collect();
        }

        let config = if needs_config {
            match query.config_directory {
                Some(directory) => Config::from_entries(
                    crate::store::config_stack::load(
                        directory,
                        Some(&self.inner),
                        None,
                        true,
                        query.config_overrides,
                    )?
                    .into_iter()
                    .map(|setting| setting.entry)
                    .collect(),
                ),
                None => Config::from_entries(self.inner.config().entries().to_vec()),
            }
        } else {
            Config::from_entries(Vec::new())
        };
        let trailer_config = if uses_trailers {
            match query.config_directory {
                Some(directory) => {
                    trailers::Config::load(Some(self), directory, query.config_overrides)?
                }
                None => trailers::Config::default(),
            }
        } else {
            trailers::Config::default()
        };
        let strict = if shortens {
            config
                .boolean(b"core", b"warnambiguousrefs")
                .ok()
                .flatten()
                .unwrap_or(true)
        } else {
            true
        };
        // Git names the end of a symbolic chain, for a listed reference
        // and for the current branch alike.
        if uses_symref {
            for target in symrefs.values_mut() {
                *target = refs.referent(target);
            }
        }
        let head = if uses_head {
            self.inner
                .head_in(&refs)?
                .0
                .map(|branch| refs.referent(&branch))
        } else {
            None
        };
        let needs_ref_lookup = tracking || (shortens && names.is_empty());
        let mut context = Context {
            headers,
            peels: IdMap::default(),
            repo: self,
            objects,
            no_table_replacements,
            names,
            include_root: query.include_root,
            strict,
            ns_present: std::cell::Cell::new([None; 6]),
            head,
            symrefs,
            refs: needs_ref_lookup.then_some(&refs),
            abbreviations: None,
            trailer_config,
            ahead_behind: HashMap::new(),
            bases: HashMap::new(),
            worktrees: None,
            describe: crate::describe::DescribeCache::default(),
            mailmap: None,
            config,
            tracking_config: OnceCell::new(),
            tracking_ids: HashMap::new(),
        };

        // A comparison used by the sort must be available for every
        // candidate. Otherwise defer the graph walk until after --count.
        let sort_counts = query.sort.iter().any(|key| {
            matches!(
                key.atom.field,
                Field::AheadBehind(_)
                    | Field::Upstream(Tracking::Track { .. } | Tracking::TrackShort)
                    | Field::Push(Tracking::Track { .. } | Tracking::TrackShort)
            )
        });
        if sort_counts {
            context.prepare_counts(query, &candidates, candidates.len(), warnings)?;
        }

        let fold = query.ignore_case;
        let compare_text = |left: &[u8], right: &[u8]| {
            if fold {
                left.iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(right.iter().map(u8::to_ascii_lowercase))
            } else {
                left.cmp(right)
            }
        };
        // A detached HEAD row always leads a branch listing.
        let compare_head = |left: &Candidate<'_>, right: &Candidate<'_>| {
            right.label.is_some().cmp(&left.label.is_some())
        };
        let compare_name = |left: &Candidate<'_>, right: &Candidate<'_>| {
            compare_text(&left.name, &right.name).then_with(|| left.name.cmp(&right.name))
        };

        // Single RefName sort keys (such as `--sort=-v:refname` or `--sort=-refname`)
        // compare candidate name slices directly in place with zero per-row allocations.
        let direct_name_sort = match query.sort {
            [key] if !key.atom.deref => match key.atom.field {
                Field::RefName(Name::Full) => Some((0usize, key.version, key.descending)),
                Field::RefName(Name::Lstrip(n)) if n >= 0 => {
                    Some((n as usize, key.version, key.descending))
                }
                _ => None,
            },
            _ => None,
        };
        if query.sort.is_empty() {
            let already_sorted = !fold
                && candidates.iter().all(|c| c.label.is_none())
                && candidates.is_sorted_by(|left, right| left.name <= right.name);
            if !already_sorted {
                candidates.sort_unstable_by(|left, right| {
                    compare_head(left, right).then_with(|| compare_name(left, right))
                });
            }
        } else if let Some((strip, version, descending)) = direct_name_sort {
            #[inline]
            fn candidate_slice<'a>(c: &'a Candidate<'_>, strip: usize) -> &'a [u8] {
                match &c.label {
                    Some(label) => label.as_ref(),
                    None if strip == 0 => &c.name,
                    None if strip == 2 && c.name.starts_with(b"refs/tags/") => &c.name[10..],
                    None => lstrip_slice(&c.name, strip),
                }
            }
            let has_label = candidates.iter().any(|c| c.label.is_some());
            candidates.sort_unstable_by(|left, right| {
                if has_label {
                    let head = compare_head(left, right);
                    if head != Ordering::Equal {
                        return head;
                    }
                }
                let (a, b) = (candidate_slice(left, strip), candidate_slice(right, strip));
                let order = if version {
                    version_compare(a, b)
                } else {
                    compare_text(a, b)
                };
                if order != Ordering::Equal {
                    return if descending { order.reverse() } else { order };
                }
                compare_name(left, right)
            });
        } else {
            let sort = query.sort;
            let keyed = std::mem::take(&mut candidates);
            let mut rows = Vec::with_capacity(keyed.len());
            for candidate in keyed {
                let mut loaded = RowObjects::default();
                let mut keys = Vec::with_capacity(sort.len());
                for key in sort {
                    let value = context.value(&key.atom, &candidate, &mut loaded)?;
                    let number = if key.atom.numeric() {
                        Some(context.number(&key.atom, &candidate, &mut loaded, &value)?)
                    } else {
                        None
                    };
                    keys.push((value, number));
                }
                rows.push(Row { candidate, keys });
            }
            rows.sort_by(|left: &Row<'_>, right: &Row<'_>| {
                let head = compare_head(&left.candidate, &right.candidate);
                if head != Ordering::Equal {
                    return head;
                }
                // The last key given is the primary one.
                for (index, key) in sort.iter().enumerate().rev() {
                    let (a, an) = &left.keys[index];
                    let (b, bn) = &right.keys[index];
                    let order = match (an, bn) {
                        (Some(a), Some(b)) => a.cmp(b),
                        _ if key.version => version_compare(a, b),
                        _ => compare_text(a, b),
                    };
                    if order != Ordering::Equal {
                        return if key.descending {
                            order.reverse()
                        } else {
                            order
                        };
                    }
                }
                compare_name(&left.candidate, &right.candidate)
            });
            candidates = rows.into_iter().map(|row| row.candidate).collect();
        }
        let limit = query.count.filter(|&n| n != 0).unwrap_or(usize::MAX);
        let is_default_for_each_ref = query.quote.is_none()
            && matches!(
                query.format.nodes.as_slice(),
                [
                    Node::Atom(Atom {
                        deref: false,
                        field: Field::ObjectName(Abbrev::Full),
                    }),
                    Node::Literal(sp),
                    Node::Atom(Atom {
                        deref: false,
                        field: Field::ObjectType,
                    }),
                    Node::Literal(tab),
                    Node::Atom(Atom {
                        deref: false,
                        field: Field::RefName(Name::Full),
                    }),
                ] if sp.as_slice() == b" " && tab.as_slice() == b"\t"
            );
        // Batch unconditional metadata in OID order so neighboring lookups
        // reuse positional index pages. Never look past --count or speculate
        // on conditional atoms.
        if candidates.len().min(limit) >= 16
            && query.format.nodes.iter().any(|node| {
                matches!(
                    node,
                    Node::Atom(Atom {
                        deref: false,
                        field: Field::ObjectType | Field::ObjectSize { .. }
                    })
                )
            })
        {
            let mut ids: Vec<_> = candidates.iter().take(limit).map(|row| row.id).collect();
            ids.sort_unstable();
            ids.dedup();
            context
                .headers
                .reserve(ids.len().saturating_sub(context.headers.len()));
            ids.retain(|id| !context.headers.contains_key(id));
            #[cfg(unix)]
            if is_default_for_each_ref
                && ids.len() >= 64
                && !refs.may_have_namespace(b"refs/replace/")
            {
                let before = context.headers.len();
                ids = self.resolve_packed_kinds_mmap(ids, &mut context.headers)?;
                let resolved = context.headers.len().saturating_sub(before);
                if resolved > 0 {
                    crate::store::count_work(|w| w.header_lookups += resolved);
                }
            }
            if !ids.is_empty() {
                #[cfg(unix)]
                if ids.len() >= 128 {
                    context.objects()?.prepare_parallel_reads(ids.len());
                }
                context.batch_headers(&ids)?;
            }
        }
        let count = candidates.len().min(limit);
        if !sort_counts {
            context.prepare_counts(query, &candidates, count, warnings)?;
        }
        let mut output = RefRows {
            bytes: Vec::with_capacity(count.saturating_mul(96)),
            ends: Vec::with_capacity(count),
        };
        let is_strip2_refname = query.quote.is_none()
            && matches!(
                query.format.nodes.as_slice(),
                [Node::Atom(Atom {
                    deref: false,
                    field: Field::RefName(Name::Lstrip(2)),
                })]
            );
        if is_default_for_each_ref {
            let mut hex = [0u8; 64];
            for candidate in candidates.iter().take(limit) {
                let (kind, _) = context.metadata(candidate.id)?;
                let kind_bytes: &[u8] = match kind {
                    ObjectKind::Commit => b"commit",
                    ObjectKind::Tree => b"tree",
                    ObjectKind::Blob => b"blob",
                    ObjectKind::Tag => b"tag",
                };
                let line = &mut output.bytes;
                line.extend_from_slice(full_hex(candidate.id, &mut hex));
                line.push(b' ');
                line.extend_from_slice(kind_bytes);
                line.push(b'\t');
                line.extend_from_slice(candidate.label.as_deref().unwrap_or(&candidate.name));
                line.push(b'\n');
                output.ends.push(line.len());
            }
            return Ok(output);
        }
        if is_strip2_refname {
            for candidate in candidates.iter().take(limit) {
                let line = &mut output.bytes;
                let text = match &candidate.label {
                    Some(label) => label.as_ref(),
                    None => candidate
                        .name
                        .strip_prefix(b"refs/tags/")
                        .unwrap_or_else(|| lstrip_slice(&candidate.name, 2)),
                };
                line.extend_from_slice(text);
                line.push(b'\n');
                output.ends.push(line.len());
            }
            return Ok(output);
        }
        let mut value = Vec::new();
        for candidate in candidates.iter().take(limit) {
            let mut loaded = RowObjects::default();
            let line = &mut output.bytes;
            if let Some(quote) = query.quote {
                for node in &query.format.nodes {
                    if let Node::Literal(bytes) = node {
                        line.extend_from_slice(bytes);
                    } else {
                        value.clear();
                        context.render(
                            std::slice::from_ref(node),
                            candidate,
                            &mut loaded,
                            &mut value,
                        )?;
                        quote.append(&value, line);
                    }
                }
            } else {
                context.render(&query.format.nodes, candidate, &mut loaded, line)?;
            }
            line.push(b'\n');
            output.ends.push(line.len());
        }
        Ok(output)
    }
}

/// Where a branch fetches from or pushes to.
struct Destination {
    remote: Option<Vec<u8>>,
    remote_ref: Option<Vec<u8>>,
    /// The local remote-tracking ref for the destination, when mapped.
    tracking: Option<Vec<u8>>,
}

/// Objects read for one row: the referenced object and its peeled target.
#[derive(Default)]
struct RowObjects {
    direct: Option<Loaded>,
    peeled: Option<Option<(ObjectId, Loaded)>>,
}

fn full_hex(id: ObjectId, buf: &mut [u8; 64]) -> &[u8] {
    let bytes = id.as_bytes();
    for (pair, &byte) in buf.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        *pair = rgit_kernel::oid::hex_byte(byte);
    }
    &buf[..bytes.len() * 2]
}

fn cached_header(
    objects: &mut InspectionObjects,
    headers: &mut IdMap<(ObjectKind, u64)>,
    id: ObjectId,
) -> Result<(ObjectKind, u64), Error> {
    use std::collections::hash_map::Entry;
    match headers.entry(id) {
        Entry::Occupied(entry) => Ok(*entry.get()),
        Entry::Vacant(entry) => Ok(*entry.insert(objects.header(id)?)),
    }
}

impl Context<'_> {
    pub(super) fn objects(&mut self) -> Result<&mut InspectionObjects, Error> {
        if self.objects.is_none() {
            let common = self.repo.common_anchor()?;
            let open = || InspectionObjects::new(self.repo, &common);
            let objs = if self.no_table_replacements {
                crate::replace::without_objects(open)?
            } else {
                open()?
            };
            self.objects = Some(objs);
        }
        self.objects
            .as_mut()
            .ok_or_else(|| Error::Other("object store unavailable".into()))
    }

    fn batch_headers(&mut self, ids: &[ObjectId]) -> Result<(), Error> {
        let _ = self.objects()?;
        let objects = self
            .objects
            .as_mut()
            .ok_or_else(|| Error::Other("object store unavailable".into()))?;
        let resolved = objects.batch_headers_optional(ids)?;
        for (&id, header) in ids.iter().zip(resolved) {
            self.headers
                .insert(id, header.ok_or(Error::MissingObject(id))?);
        }
        Ok(())
    }

    fn metadata(&mut self, id: ObjectId) -> Result<(ObjectKind, u64), Error> {
        if let Some(&meta) = self.headers.get(&id) {
            return Ok(meta);
        }
        let meta = self.objects()?.header(id)?;
        self.headers.insert(id, meta);
        Ok(meta)
    }

    fn peeled_id(
        &mut self,
        candidate: &Candidate<'_>,
        row: &mut RowObjects,
    ) -> Result<Option<ObjectId>, Error> {
        if let Some(&id) = self.peels.get(&candidate.id) {
            return Ok(Some(id));
        }
        // A stored peel in packed-refs (`^<oid>`) or reftable (`RefValue::Peeled`)
        // only exists for annotated tags. When no replacement refs are active,
        // return it directly without opening the ODB or reading the tag header.
        if let Some(id) = candidate.peeled {
            let no_replacements = self.no_table_replacements
                || self
                    .objects
                    .as_ref()
                    .is_some_and(|objs| !objs.has_replacements());
            if no_replacements || !self.objects()?.has_replacements() {
                self.peels.insert(candidate.id, id);
                return Ok(Some(id));
            }
        }
        if self.metadata(candidate.id)?.0 != ObjectKind::Tag {
            return Ok(None);
        }
        // A replacement at any intermediate tag invalidates the stored peel.
        if let Some(id) = candidate.peeled
            && !self.objects()?.has_replacements()
        {
            return Ok(Some(id));
        }
        let hash = self.repo.object_hash();
        let mut id = object_link(&self.direct(candidate, row)?.data, b"object ", hash)?;
        for _ in 0..64 {
            if self.metadata(id)?.0 != ObjectKind::Tag {
                self.peels.insert(candidate.id, id);
                return Ok(Some(id));
            }
            let (_, data) = self.objects()?.read(id)?;
            id = object_link(&data, b"object ", hash)?;
        }
        Err(Error::PeelLimit)
    }

    fn direct<'a>(
        &mut self,
        candidate: &Candidate<'_>,
        row: &'a mut RowObjects,
    ) -> Result<&'a Loaded, Error> {
        if row.direct.is_none() {
            let (kind, data) = self.objects()?.read(candidate.id)?;
            self.headers.insert(candidate.id, (kind, data.len() as u64));
            row.direct = Some(Loaded { kind, data });
        }
        row.direct
            .as_ref()
            .ok_or(Error::MissingObject(candidate.id))
    }

    fn peeled<'a>(
        &mut self,
        candidate: &Candidate<'_>,
        row: &'a mut RowObjects,
    ) -> Result<Option<(&'a Loaded, ObjectId)>, Error> {
        if row.peeled.is_none() {
            row.peeled = Some(if let Some(id) = self.peeled_id(candidate, row)? {
                let (kind, data) = self.objects()?.read(id)?;
                Some((id, Loaded { kind, data }))
            } else {
                None
            });
        }
        Ok(row
            .peeled
            .as_ref()
            .and_then(Option::as_ref)
            .map(|(id, loaded)| (loaded, *id)))
    }

    fn short_name(&self, full: &[u8]) -> Vec<u8> {
        if !self.names.is_empty() {
            let listed = |name: &[u8]| {
                self.names
                    .binary_search_by(|listed| listed.as_ref().cmp(name))
                    .is_ok()
            };
            shorten_among(full, listed, self.strict)
        } else if let Some(refs) = self.refs {
            let include_root = self.include_root;
            let ns_may_exist = |rule_idx: usize, prefix: &[u8]| -> bool {
                if prefix.is_empty() || prefix == b"refs/" {
                    return true;
                }
                let mut cache = self.ns_present.get();
                if let Some(present) = cache[rule_idx] {
                    return present;
                }
                let present = refs.may_have_namespace(prefix);
                cache[rule_idx] = Some(present);
                self.ns_present.set(cache);
                present
            };
            let listed = |name: &[u8]| {
                if !include_root && !name.starts_with(b"refs/") {
                    return false;
                }
                for (idx, &(prefix, _)) in SHORTEN_RULES.iter().enumerate().skip(2) {
                    if name.starts_with(prefix) && !ns_may_exist(idx, prefix) {
                        return false;
                    }
                }
                refs.has_ref_name(name)
            };
            shorten_among(full, listed, self.strict)
        } else {
            shorten_among(full, |_| false, self.strict)
        }
    }

    fn name(&self, full: &[u8], style: Name) -> Vec<u8> {
        match style {
            Name::Full => full.to_vec(),
            Name::Short => self.short_name(full),
            other => strip_components(full, other),
        }
    }

    fn abbreviate(&mut self, id: ObjectId, length: Option<usize>) -> Result<Vec<u8>, Error> {
        if self.abbreviations.is_none() {
            self.abbreviations = Some(self.repo.abbreviations(None)?);
        }
        Ok(self
            .abbreviations
            .as_mut()
            .ok_or(Error::PeelLimit)?
            .abbreviate_to(id, length.map(|n| n.max(4)))?
            .into_bytes())
    }

    fn id_text(&mut self, id: ObjectId, abbrev: Abbrev) -> Result<Vec<u8>, Error> {
        match abbrev {
            Abbrev::Full => Ok(full_hex(id, &mut [0; 64]).to_vec()),
            Abbrev::Short(length) => self.abbreviate(id, length),
        }
    }

    // Branch and remote names are case sensitive. Keep each subsection in
    // file order so last-value lookups and ordered refspecs still agree with
    // the complete stack. Only tracking atoms need this index.
    fn tracking_section(&self, subsection: Option<&[u8]>) -> Option<&Config> {
        let groups = self.tracking_config.get_or_init(|| {
            let entries = self.config.entries();
            crate::store::count_work(|work| work.tracking_config_entries += entries.len());
            let mut groups = HashMap::<Vec<u8>, Vec<_>>::new();
            for entry in entries {
                if matches!(entry.section.as_ref(), b"branch" | b"remote" | b"push") {
                    let name = entry.subsection.as_deref().unwrap_or_default();
                    groups.entry(name.to_vec()).or_default().push(entry.clone());
                }
            }
            groups
                .into_iter()
                .map(|(name, entries)| (name, Config::from_entries(entries)))
                .collect()
        });
        let group = groups.get(subsection.unwrap_or_default())?;
        crate::store::count_work(|work| work.tracking_config_entries += group.entries().len());
        Some(group)
    }

    fn config_value(
        &self,
        section: &[u8],
        subsection: Option<&[u8]>,
        key: &[u8],
    ) -> Option<Vec<u8>> {
        self.tracking_section(subsection)?
            .get(section, subsection, key)
            .and_then(|entry| entry.value.clone())
    }

    /// The branch's upstream: (remote, merge ref, local tracking ref).
    fn upstream(&self, branch: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let remote = self.config_value(b"branch", Some(branch), b"remote")?;
        let merge = self.config_value(b"branch", Some(branch), b"merge")?;
        let tracking = if remote == b"." {
            merge.clone()
        } else {
            crate::branch_query::fetch_destination(
                self.tracking_section(Some(&remote))?,
                &remote,
                &merge,
            )?
        };
        Some((remote, merge, tracking))
    }

    /// The push destination of a branch. The remote name is reported only
    /// when configured; the remote ref only for an explicit push mapping.
    fn push(&self, branch: &[u8]) -> Destination {
        let fetch_remote = self.config_value(b"branch", Some(branch), b"remote");
        let configured = self
            .config_value(b"branch", Some(branch), b"pushremote")
            .or_else(|| self.config_value(b"remote", None, b"pushdefault"))
            .or_else(|| fetch_remote.clone());
        let remote = configured.clone().unwrap_or_else(|| b"origin".to_vec());
        let triangular = remote.as_slice() != fetch_remote.as_deref().unwrap_or(b"origin");
        let mode = self
            .config_value(b"push", None, b"default")
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_else(|| b"simple".to_vec());
        let local = [b"refs/heads/".as_slice(), branch].concat();
        let remote_config = self.tracking_section(Some(&remote));
        let explicit = remote_config
            .into_iter()
            .flat_map(Config::entries)
            .filter(|entry| {
                entry.section.as_ref() == b"remote"
                    && entry.subsection.as_deref() == Some(remote.as_slice())
                    && entry.name == b"push"
            })
            .filter_map(|entry| entry.value.as_deref())
            .find_map(|spec| {
                let spec = spec.strip_prefix(b"+").unwrap_or(spec);
                let (source, dest) = match spec.iter().position(|&b| b == b':') {
                    Some(colon) => (&spec[..colon], &spec[colon + 1..]),
                    None => (spec, spec),
                };
                crate::branch_query::map_refspec(source, dest, &local)
            });
        let current = || {
            crate::branch_query::fetch_destination(
                remote_config?,
                &remote,
                explicit.as_deref().unwrap_or(&local),
            )
        };
        let tracking = match mode.as_slice() {
            b"nothing" => None,
            b"current" | b"matching" => current(),
            b"upstream" => {
                if triangular {
                    None
                } else {
                    self.upstream(branch).map(|(_, _, tracking)| tracking)
                }
            }
            _ => {
                if triangular {
                    current()
                } else {
                    self.upstream(branch)
                        .filter(|(_, merge, _)| *merge == local)
                        .map(|(_, _, tracking)| tracking)
                }
            }
        };
        Destination {
            remote: configured,
            remote_ref: explicit,
            tracking,
        }
    }

    fn tracking_id(&mut self, tracking: &[u8]) -> Result<Option<ObjectId>, Error> {
        // Rendering must use the same destination as the batched walk,
        // even if a loose tracking ref moves between the two passes.
        if let Some(id) = self.tracking_ids.get(tracking) {
            return Ok(*id);
        }
        let other = match &self.refs {
            Some(view) => view.exact_ref_id(tracking),
            None => self.repo.inner.exact_ref_id(tracking),
        };
        let id = match other {
            Ok(id) => id.map(ObjectId::from),
            Err(crate::store::Error::MissingRef(_)) => None,
            Err(error) => return Err(error.into()),
        };
        self.tracking_ids.insert(tracking.to_vec(), id);
        Ok(id)
    }

    fn track(
        &mut self,
        candidate: &Candidate<'_>,
        tracking: &[u8],
        style: Tracking,
    ) -> Result<Vec<u8>, Error> {
        let Some(other) = self.tracking_id(tracking)? else {
            return Ok(match style {
                Tracking::Track { brackets: true } => b"[gone]".to_vec(),
                Tracking::Track { brackets: false } => b"gone".to_vec(),
                _ => Vec::new(),
            });
        };
        let (ahead, behind) = self.counts((candidate.id, other))?;
        Ok(match style {
            Tracking::TrackShort => match (ahead, behind) {
                (0, 0) => b"=".to_vec(),
                (_, 0) => b">".to_vec(),
                (0, _) => b"<".to_vec(),
                _ => b"<>".to_vec(),
            },
            Tracking::Track { brackets } => {
                let text = match (ahead, behind) {
                    (0, 0) => return Ok(Vec::new()),
                    (ahead, 0) => format!("ahead {ahead}"),
                    (0, behind) => format!("behind {behind}"),
                    (ahead, behind) => format!("ahead {ahead}, behind {behind}"),
                };
                if brackets {
                    format!("[{text}]").into_bytes()
                } else {
                    text.into_bytes()
                }
            }
            _ => Vec::new(),
        })
    }

    fn destination(&self, candidate: &Candidate<'_>, push: bool) -> Option<Destination> {
        if candidate.label.is_some() {
            return None;
        }
        let branch = candidate.name.strip_prefix(b"refs/heads/")?;
        if push {
            return Some(self.push(branch));
        }
        let (remote, merge, tracking) = self.upstream(branch)?;
        Some(Destination {
            remote: Some(remote),
            remote_ref: Some(merge),
            tracking: Some(tracking),
        })
    }

    fn tracking_value(
        &mut self,
        candidate: &Candidate<'_>,
        style: Tracking,
        push: bool,
    ) -> Result<Vec<u8>, Error> {
        let Some(destination) = self.destination(candidate, push) else {
            return Ok(Vec::new());
        };
        let Destination {
            remote,
            remote_ref,
            tracking,
        } = destination;
        Ok(match style {
            Tracking::RemoteName => remote.unwrap_or_default(),
            Tracking::RemoteRef => remote_ref.unwrap_or_default(),
            Tracking::Name(name) => match tracking {
                Some(tracking) => self.name(&tracking, name),
                None => Vec::new(),
            },
            Tracking::Track { .. } | Tracking::TrackShort => match tracking {
                Some(tracking) => self.track(candidate, &tracking, style)?,
                None => Vec::new(),
            },
        })
    }

    fn value(
        &mut self,
        atom: &Atom,
        candidate: &Candidate<'_>,
        row: &mut RowObjects,
    ) -> Result<Vec<u8>, Error> {
        match &atom.field {
            Field::ObjectName(_)
            | Field::ObjectType
            | Field::ObjectSize { .. }
            | Field::Raw { size: true } => {
                let id = if atom.deref {
                    let Some(id) = self.peeled_id(candidate, row)? else {
                        return Ok(Vec::new());
                    };
                    id
                } else {
                    candidate.id
                };
                if let Field::ObjectName(abbrev) = &atom.field {
                    return self.id_text(id, *abbrev);
                }
                let (kind, size) = match &row.direct {
                    Some(object) if !atom.deref => (object.kind, object.data.len() as u64),
                    _ => self.metadata(id)?,
                };
                return Ok(match atom.field {
                    Field::ObjectType => kind.as_str().as_bytes().to_vec(),
                    Field::ObjectSize { disk: true } => self
                        .objects()?
                        .disk_size(id)?
                        .unwrap_or_default()
                        .to_string()
                        .into_bytes(),
                    _ => size.to_string().into_bytes(),
                });
            }
            Field::RefName(style) => {
                let mut value = match &candidate.label {
                    Some(label) => label.to_vec(),
                    None => self.name(&candidate.name, *style),
                };
                if atom.deref {
                    value.extend_from_slice(b"^{}");
                }
                return Ok(value);
            }
            Field::Symref(style) => {
                return Ok(match self.symrefs.get(candidate.name.as_ref()) {
                    Some(target) if candidate.label.is_none() => {
                        let target = target.clone();
                        self.name(&target, *style)
                    }
                    _ => Vec::new(),
                });
            }
            Field::WorktreePath => {
                if self.worktrees.is_none() {
                    let mut paths = HashMap::new();
                    for (branch, path) in crate::write::LocalRepository::checked_out_worktree_paths(
                        &self.repo.inner,
                        false,
                    )? {
                        paths.insert(
                            branch,
                            crate::fsx::git_path_spelling(
                                path.into_os_string().into_encoded_bytes(),
                                cfg!(windows),
                            ),
                        );
                    }
                    self.worktrees = Some(paths);
                }
                return Ok(self
                    .worktrees
                    .as_ref()
                    .and_then(|paths| paths.get(candidate.name.as_ref()))
                    .cloned()
                    .unwrap_or_default());
            }
            Field::AheadBehind(base) => {
                let base = match self.bases.get(base) {
                    Some(id) => *id,
                    None => {
                        let id = self.repo.commit_id(BStr::new(base.as_bytes()))?;
                        self.bases.insert(base.clone(), id);
                        id
                    }
                };
                let id = self.peeled_id(candidate, row)?.unwrap_or(candidate.id);
                if self.metadata(id)?.0 != ObjectKind::Commit {
                    return Ok(Vec::new());
                }
                let (ahead, behind) = self.counts((id, base))?;
                return Ok(format!("{ahead} {behind}").into_bytes());
            }
            Field::Head => {
                let current = candidate.label.is_some()
                    || self.head.as_deref() == Some(candidate.name.as_ref());
                return Ok(if current { b"*" } else { b" " }.to_vec());
            }
            Field::Describe(options) => {
                let commit = if atom.deref {
                    match self.peeled(candidate, row)? {
                        Some((object, id)) if object.kind == ObjectKind::Commit => id,
                        _ => return Ok(Vec::new()),
                    }
                } else {
                    let direct = self.direct(candidate, row)?.kind;
                    match self.peeled(candidate, row)? {
                        Some((object, id)) if object.kind == ObjectKind::Commit => id,
                        None if direct == ObjectKind::Commit => candidate.id,
                        _ => return Ok(Vec::new()),
                    }
                };
                if self.abbreviations.is_none() {
                    self.abbreviations = Some(self.repo.abbreviations(None)?);
                }
                let abbreviations = self.abbreviations.as_mut().ok_or(Error::PeelLimit)?;
                let described =
                    self.describe
                        .describe_commit(self.repo, commit, options, |id, len| {
                            abbreviations.abbreviate_to(id, len.map(|n| n.max(4)))
                        })?;
                return Ok(described.unwrap_or_default());
            }
            Field::Upstream(style) => return self.tracking_value(candidate, *style, false),
            Field::Push(style) => return self.tracking_value(candidate, *style, true),
            Field::Color => return Ok(Vec::new()),
            _ => {}
        }
        let hash = self.repo.object_hash();
        let (kind, data) = if atom.deref {
            match self.peeled(candidate, row)? {
                Some((loaded, _)) => (loaded.kind, loaded.data.clone()),
                None => return Ok(Vec::new()),
            }
        } else {
            let loaded = self.direct(candidate, row)?;
            (loaded.kind, loaded.data.clone())
        };
        Ok(match &atom.field {
            Field::Raw { size: false } => data,
            Field::Tree(abbrev) => {
                if kind != ObjectKind::Commit {
                    return Ok(Vec::new());
                }
                let tree = object_link(&data, b"tree ", hash)?;
                self.id_text(tree, *abbrev)?
            }
            Field::Parent(abbrev) => {
                if kind != ObjectKind::Commit {
                    return Ok(Vec::new());
                }
                let parents = Commit::parse(&data, hash)?.parents;
                let mut out = Vec::new();
                for (index, parent) in parents.into_iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    out.extend(self.id_text(parent, *abbrev)?);
                }
                out
            }
            Field::NumParent => {
                if kind != ObjectKind::Commit {
                    return Ok(Vec::new());
                }
                Commit::parse(&data, hash)?
                    .parents
                    .len()
                    .to_string()
                    .into_bytes()
            }
            Field::Object | Field::Type | Field::Tag => {
                if kind != ObjectKind::Tag {
                    return Ok(Vec::new());
                }
                let key: &[u8] = match atom.field {
                    Field::Object => b"object",
                    Field::Type => b"type",
                    _ => b"tag",
                };
                header(&data, key).unwrap_or_default().to_vec()
            }
            Field::Person(role, part) => {
                let key: &[u8] = match (role, kind) {
                    (Role::Author, ObjectKind::Commit) => b"author",
                    (Role::Committer, ObjectKind::Commit) | (Role::Creator, ObjectKind::Commit) => {
                        b"committer"
                    }
                    (Role::Tagger, ObjectKind::Tag) | (Role::Creator, ObjectKind::Tag) => b"tagger",
                    _ => return Ok(Vec::new()),
                };
                let Some(raw) = header(&data, key) else {
                    return Ok(Vec::new());
                };
                let Ok(person) = Person::parse(raw) else {
                    return Ok(Vec::new());
                };
                let use_mailmap = matches!(
                    part,
                    PersonPart::Name { mailmap: true } | PersonPart::Email { mailmap: true, .. }
                );
                let (name, email) = if use_mailmap {
                    if self.mailmap.is_none() {
                        self.mailmap = Some(crate::mailmap::Mailmap::from_repo_config(
                            self.repo,
                            &self.config,
                        )?);
                    }
                    let mapped = self
                        .mailmap
                        .as_ref()
                        .ok_or(Error::PeelLimit)?
                        .map_person(&person);
                    (mapped.name.to_vec(), mapped.email.to_vec())
                } else {
                    (person.name.to_vec(), person.email.to_vec())
                };
                match part {
                    PersonPart::Whole => raw.to_vec(),
                    PersonPart::Name { .. } => name,
                    PersonPart::Email { trim, local, .. } => {
                        let mut email = email.as_slice();
                        if *local {
                            email = email.split(|&b| b == b'@').next().unwrap_or(email);
                        }
                        if *trim || *local {
                            email.to_vec()
                        } else {
                            [b"<", email, b">"].concat()
                        }
                    }
                    PersonPart::Date(style) => {
                        Date::parse(Some(style))?.render(&person).into_bytes()
                    }
                }
            }
            Field::Contents(part) => {
                if !matches!(kind, ObjectKind::Commit | ObjectKind::Tag) {
                    return Ok(Vec::new());
                }
                let message = split_message(&data)
                    .map(|(_, message)| message)
                    .unwrap_or(&[]);
                let (contents, signature) = if kind == ObjectKind::Tag {
                    split_signature(message)
                } else {
                    (message, &[][..])
                };
                match part {
                    Contents::All => message.to_vec(),
                    Contents::Subject => commit_subject(contents),
                    Contents::Body => body(contents).to_vec(),
                    Contents::Signature => signature.to_vec(),
                    Contents::Size => message.len().to_string().into_bytes(),
                    Contents::Lines(count) => {
                        let text = contents.strip_suffix(b"\n").unwrap_or(contents);
                        let mut out = Vec::new();
                        if !text.is_empty() {
                            for (index, line) in
                                text.split(|&b| b == b'\n').take(*count).enumerate()
                            {
                                if index > 0 {
                                    out.extend_from_slice(b"\n    ");
                                }
                                out.extend_from_slice(line);
                            }
                        }
                        out
                    }
                }
            }
            Field::Trailers(display) => {
                if !matches!(kind, ObjectKind::Commit | ObjectKind::Tag) {
                    return Ok(Vec::new());
                }
                let message = split_message(&data)
                    .map(|(_, message)| message)
                    .unwrap_or(&[]);
                let contents = if kind == ObjectKind::Tag {
                    split_signature(message).0
                } else {
                    message
                };
                trailers::display(contents, &self.trailer_config, display)
            }
            Field::ObjectName(_)
            | Field::ObjectType
            | Field::ObjectSize { .. }
            | Field::Raw { size: true }
            | Field::RefName(_)
            | Field::Symref(_)
            | Field::Head
            | Field::WorktreePath
            | Field::AheadBehind(_)
            | Field::Describe(_)
            | Field::Upstream(_)
            | Field::Push(_)
            | Field::Color => Vec::new(),
        })
    }

    fn number(
        &mut self,
        atom: &Atom,
        candidate: &Candidate<'_>,
        row: &mut RowObjects,
        value: &[u8],
    ) -> Result<i128, Error> {
        if let Field::Person(_, PersonPart::Date(_)) = &atom.field {
            let raw = self.value(
                &Atom {
                    deref: atom.deref,
                    field: Field::Person(
                        match &atom.field {
                            Field::Person(role, _) => *role,
                            _ => Role::Creator,
                        },
                        PersonPart::Whole,
                    ),
                },
                candidate,
                row,
            )?;
            return Ok(Person::parse(&raw).map_or(0, |person| i128::from(person.seconds)));
        }
        Ok(std::str::from_utf8(value)
            .ok()
            .and_then(|text| text.parse::<i128>().ok())
            .unwrap_or(0))
    }

    fn render(
        &mut self,
        nodes: &[Node],
        candidate: &Candidate<'_>,
        row: &mut RowObjects,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        for node in nodes {
            match node {
                Node::Literal(bytes) => out.extend_from_slice(bytes),
                Node::Atom(atom) => match atom {
                    // The default listing needs no intermediate values.
                    Atom {
                        deref: false,
                        field: Field::ObjectName(Abbrev::Full),
                    } => {
                        out.extend_from_slice(full_hex(candidate.id, &mut [0; 64]));
                    }
                    Atom {
                        deref: false,
                        field: Field::RefName(Name::Full),
                    } if candidate.label.is_none() => out.extend_from_slice(&candidate.name),
                    Atom {
                        deref: false,
                        field: Field::RefName(Name::Lstrip(count)),
                    } if candidate.label.is_none() && *count >= 0 => {
                        out.extend_from_slice(lstrip_slice(&candidate.name, *count as usize));
                    }
                    Atom {
                        deref: false,
                        field: Field::ObjectType,
                    } if row.direct.is_none() => {
                        let (kind, _) = self.metadata(candidate.id)?;
                        out.extend_from_slice(kind.as_str().as_bytes());
                    }
                    _ => {
                        let value = self.value(atom, candidate, row)?;
                        out.extend_from_slice(&value);
                    }
                },
                Node::If {
                    condition,
                    test,
                    then,
                    otherwise,
                } => {
                    let mut tested = Vec::new();
                    self.render(test, candidate, row, &mut tested)?;
                    let chosen = match condition {
                        Condition::NonEmpty => tested.iter().any(|b| !b.is_ascii_whitespace()),
                        Condition::Equals(value) => &tested == value,
                        Condition::NotEquals(value) => &tested != value,
                    };
                    self.render(if chosen { then } else { otherwise }, candidate, row, out)?;
                }
                Node::Align {
                    width,
                    position,
                    body,
                } => {
                    let mut inner = Vec::new();
                    self.render(body, candidate, row, &mut inner)?;
                    let pad = width.saturating_sub(display_width(&inner));
                    let (left, right) = match position {
                        Position::Left => (0, pad),
                        Position::Right => (pad, 0),
                        Position::Middle => (pad / 2, pad - pad / 2),
                    };
                    out.extend(std::iter::repeat_n(b' ', left));
                    out.extend_from_slice(&inner);
                    out.extend(std::iter::repeat_n(b' ', right));
                }
            }
        }
        Ok(())
    }
}

/// Evaluate `%(if)` conditions alone, for model tests of the parser.
#[cfg(test)]
fn render_static(format: &Format, values: &dyn Fn(&Atom) -> Vec<u8>) -> Vec<u8> {
    fn walk(nodes: &[Node], values: &dyn Fn(&Atom) -> Vec<u8>, out: &mut Vec<u8>) {
        for node in nodes {
            match node {
                Node::Literal(bytes) => out.extend_from_slice(bytes),
                Node::Atom(atom) => out.extend(values(atom)),
                Node::If {
                    condition,
                    test,
                    then,
                    otherwise,
                } => {
                    let mut tested = Vec::new();
                    walk(test, values, &mut tested);
                    let chosen = match condition {
                        Condition::NonEmpty => tested.iter().any(|b| !b.is_ascii_whitespace()),
                        Condition::Equals(value) => &tested == value,
                        Condition::NotEquals(value) => &tested != value,
                    };
                    walk(if chosen { then } else { otherwise }, values, out);
                }
                Node::Align { body, .. } => walk(body, values, out),
            }
        }
    }
    let mut out = Vec::new();
    walk(&format.nodes, values, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refname() -> Atom {
        Atom {
            deref: false,
            field: Field::RefName(Name::Full),
        }
    }

    #[test]
    fn parses_nested_conditionals() -> Result<(), Error> {
        let format = Format::parse(
            "a%(if)%(refname)%(then)[%(if:equals=x)%(HEAD)%(then)y%(end)]%(else)n%(end)b",
        )?;
        assert_eq!(
            format.nodes,
            vec![
                Node::Literal(b"a".to_vec()),
                Node::If {
                    condition: Condition::NonEmpty,
                    test: vec![Node::Atom(refname())],
                    then: vec![
                        Node::Literal(b"[".to_vec()),
                        Node::If {
                            condition: Condition::Equals(b"x".to_vec()),
                            test: vec![Node::Atom(Atom {
                                deref: false,
                                field: Field::Head
                            })],
                            then: vec![Node::Literal(b"y".to_vec())],
                            otherwise: Vec::new(),
                        },
                        Node::Literal(b"]".to_vec()),
                    ],
                    otherwise: vec![Node::Literal(b"n".to_vec())],
                },
                Node::Literal(b"b".to_vec()),
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_unbalanced_conditionals() {
        for (format, message) in [
            ("%(if)x%(then)a", "format: %(end) atom missing"),
            ("%(then)a", "format: %(then) atom used without a %(if) atom"),
            (
                "%(if)x%(else)b%(end)",
                "format: %(else) atom used without a %(then) atom",
            ),
            (
                "%(end)",
                "format: %(end) atom used without corresponding atom",
            ),
            (
                "%(if)x%(then)a%(else)b%(else)c%(end)",
                "format: %(else) atom used more than once",
            ),
            (
                "%(if)x%(then)a%(then)b%(end)",
                "format: %(then) atom used more than once",
            ),
            (
                "%(if)x%(end)",
                "format: %(if) atom used without a %(then) atom",
            ),
            ("%(bogus)", "unknown field name: bogus"),
        ] {
            match Format::parse(format) {
                Err(error) => assert_eq!(error.to_string(), message, "{format}"),
                Ok(_) => panic!("{format} parsed"),
            }
        }
    }

    /// A tiny deterministic generator so the model test needs no crates.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % bound
        }
    }

    /// A reference model of `%(if)` evaluation: generate a random tree,
    /// print it as a format string, and compare the parsed rendering with
    /// direct evaluation of the generated tree.
    #[derive(Debug)]
    enum Model {
        Text(&'static str),
        Value(usize),
        If {
            equals: Option<&'static str>,
            negate: bool,
            test: Vec<Model>,
            then: Vec<Model>,
            otherwise: Option<Vec<Model>>,
        },
    }

    const VALUES: [&str; 4] = ["", " ", "main", "x y"];
    const ATOMS: [&str; 4] = ["objecttype", "refname", "symref", "HEAD"];
    const TEXTS: [&str; 4] = ["a", "b c", "", "%%"];

    fn generate(rng: &mut Lcg, depth: usize) -> Vec<Model> {
        (0..rng.next(4))
            .map(|_| match rng.next(if depth == 0 { 2 } else { 3 }) {
                0 => Model::Text(TEXTS[rng.next(TEXTS.len())]),
                1 => Model::Value(rng.next(VALUES.len())),
                _ => Model::If {
                    equals: [None, Some("main"), Some("")][rng.next(3)],
                    negate: rng.next(2) == 0,
                    test: generate(rng, depth - 1),
                    then: generate(rng, depth - 1),
                    otherwise: (rng.next(2) == 0).then(|| generate(rng, depth - 1)),
                },
            })
            .collect()
    }

    fn print(models: &[Model], out: &mut String) {
        for model in models {
            match model {
                Model::Text(text) => out.push_str(text),
                Model::Value(index) => {
                    out.push_str("%(");
                    out.push_str(ATOMS[*index]);
                    out.push(')');
                }
                Model::If {
                    equals,
                    negate,
                    test,
                    then,
                    otherwise,
                } => {
                    match equals {
                        None => out.push_str("%(if)"),
                        Some(value) if *negate => {
                            out.push_str("%(if:notequals=");
                            out.push_str(value);
                            out.push(')');
                        }
                        Some(value) => {
                            out.push_str("%(if:equals=");
                            out.push_str(value);
                            out.push(')');
                        }
                    }
                    print(test, out);
                    out.push_str("%(then)");
                    print(then, out);
                    if let Some(otherwise) = otherwise {
                        out.push_str("%(else)");
                        print(otherwise, out);
                    }
                    out.push_str("%(end)");
                }
            }
        }
    }

    fn evaluate(models: &[Model], out: &mut Vec<u8>) {
        for model in models {
            match model {
                Model::Text(text) => out.extend_from_slice(text.replace("%%", "%").as_bytes()),
                Model::Value(index) => out.extend_from_slice(VALUES[*index].as_bytes()),
                Model::If {
                    equals,
                    negate,
                    test,
                    then,
                    otherwise,
                } => {
                    let mut tested = Vec::new();
                    evaluate(test, &mut tested);
                    let chosen = match equals {
                        None => !tested.trim_ascii().is_empty(),
                        Some(value) => (tested == value.as_bytes()) != *negate,
                    };
                    if chosen {
                        evaluate(then, out);
                    } else if let Some(otherwise) = otherwise {
                        evaluate(otherwise, out);
                    }
                }
            }
        }
    }

    #[test]
    fn conditional_rendering_matches_the_model() -> Result<(), Error> {
        let mut rng = Lcg(0x005e_ed48);
        for _ in 0..2000 {
            let model = generate(&mut rng, 3);
            let mut text = String::new();
            print(&model, &mut text);
            let format = Format::parse(&text)?;
            let rendered = render_static(&format, &|atom| {
                let index = match &atom.field {
                    Field::ObjectType => 0,
                    Field::RefName(_) => 1,
                    Field::Symref(_) => 2,
                    _ => 3,
                };
                VALUES[index].as_bytes().to_vec()
            });
            let mut expected = Vec::new();
            evaluate(&model, &mut expected);
            assert_eq!(rendered, expected, "{text}");
        }
        Ok(())
    }

    #[test]
    fn shortens_with_strict_and_lenient_ambiguity() {
        let names: BTreeSet<Vec<u8>> = [
            b"refs/heads/three".to_vec(),
            b"refs/remotes/three".to_vec(),
            b"refs/heads/main".to_vec(),
            b"refs/remotes/origin/HEAD".to_vec(),
            b"refs/tags/v1".to_vec(),
        ]
        .into_iter()
        .collect();
        assert_eq!(shorten(b"refs/heads/three", &names, true), b"heads/three");
        assert_eq!(shorten(b"refs/heads/three", &names, false), b"three");
        assert_eq!(
            shorten(b"refs/remotes/three", &names, false),
            b"remotes/three"
        );
        assert_eq!(
            shorten(b"refs/remotes/origin/HEAD", &names, true),
            b"origin"
        );
        assert_eq!(shorten(b"refs/heads/main", &names, true), b"main");
        assert_eq!(shorten(b"refs/tags/v1", &names, true), b"v1");
        assert_eq!(shorten(b"refs/heads/HEAD", &names, true), b"heads/HEAD");
    }

    #[test]
    fn strips_components_from_either_end() {
        let name = b"refs/heads/a/b";
        assert_eq!(strip_components(name, Name::Lstrip(2)), b"a/b");
        assert_eq!(strip_components(name, Name::Lstrip(-1)), b"b");
        assert_eq!(strip_components(name, Name::Lstrip(9)), b"");
        assert_eq!(strip_components(name, Name::Lstrip(-9)), name);
        assert_eq!(strip_components(name, Name::Rstrip(1)), b"refs/heads/a");
        assert_eq!(strip_components(name, Name::Rstrip(-2)), b"refs/heads");
        assert_eq!(strip_components(name, Name::Rstrip(9)), b"");
        assert_eq!(strip_components(name, Name::Rstrip(-9)), name);
    }

    #[test]
    fn version_order_compares_numbers_by_value() {
        assert_eq!(version_compare(b"v1.10", b"v1.9"), Ordering::Greater);
        assert_eq!(version_compare(b"v1.009", b"v1.9"), Ordering::Less);
        assert_eq!(version_compare(b"v2", b"v10"), Ordering::Less);
        assert_eq!(version_compare(b"a", b"ab"), Ordering::Less);
    }

    #[test]
    fn splits_bodies_and_signatures() {
        assert_eq!(body(b"subject\n"), b"");
        assert_eq!(body(b"sub\nject\n\n\npara\n"), b"para\n");
        let (contents, signature) = split_signature(
            b"msg\n-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----\n",
        );
        assert_eq!(contents, b"msg\n");
        assert!(signature.starts_with(b"-----BEGIN PGP"));
    }
}
