use std::{cmp::Ordering, collections::BTreeSet, io::Write};

use rgit_core::{
    ObjectKind, Reference, Repository,
    log_show::Commit,
    plumbing::{Object, ObjectReader},
};

use crate::{
    Result,
    pretty::{date, subject},
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Atom {
    ObjectName,
    ObjectType,
    ObjectSize,
    RefName,
    ShortName,
    Subject,
    Author,
    AuthorEmail,
    Committer,
    CommitterEmail,
    AuthorDate,
    CommitterDate,
    AuthorUnix,
    CommitterUnix,
}

impl Atom {
    fn parse(key: &str) -> Result<Self> {
        Ok(match key {
            "objectname" => Self::ObjectName,
            "objecttype" => Self::ObjectType,
            "objectsize" => Self::ObjectSize,
            "refname" => Self::RefName,
            "refname:short" => Self::ShortName,
            "subject" => Self::Subject,
            "authorname" => Self::Author,
            "authoremail" => Self::AuthorEmail,
            "committername" => Self::Committer,
            "committeremail" => Self::CommitterEmail,
            "authordate" => Self::AuthorDate,
            "committerdate" => Self::CommitterDate,
            "authordate:unix" => Self::AuthorUnix,
            "committerdate:unix" => Self::CommitterUnix,
            _ => return Err(format!("unsupported reference atom {key}").into()),
        })
    }
}

enum Piece<'a> {
    Bytes(&'a [u8]),
    Escape(u8),
    Field(Atom),
}

fn parse_format(mut text: &str) -> Result<Vec<Piece<'_>>> {
    let mut pieces = Vec::new();
    while let Some(pos) = text.find('%') {
        pieces.push(Piece::Bytes(&text.as_bytes()[..pos]));
        text = &text[pos + 1..];
        if let Some(rest) = text.strip_prefix('(') {
            let (key, rest) = rest
                .split_once(')')
                .ok_or("unterminated reference format atom")?;
            pieces.push(Piece::Field(Atom::parse(key)?));
            text = rest;
        } else if let Some(rest) = text.strip_prefix('%') {
            pieces.push(Piece::Escape(b'%'));
            text = rest;
        } else if let Some(hex) = text.get(..2)
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            pieces.push(Piece::Escape(value));
            text = &text[2..];
        } else {
            pieces.push(Piece::Escape(b'%'));
        }
    }
    pieces.push(Piece::Bytes(text.as_bytes()));
    Ok(pieces)
}

struct Value {
    bytes: Vec<u8>,
    number: Option<i128>,
}

impl Value {
    fn compare(&self, other: &Self) -> Ordering {
        match (self.number, other.number) {
            (None, None) => self.bytes.cmp(&other.bytes),
            _ => self
                .number
                .unwrap_or_default()
                .cmp(&other.number.unwrap_or_default()),
        }
    }
}

fn atom_value(
    atom: Atom,
    reference: &Reference,
    names: &BTreeSet<Vec<u8>>,
    object: Option<&Object>,
    commit: Option<&Commit<'_>>,
) -> Value {
    let mut number = None;
    let bytes = match atom {
        Atom::RefName => reference.name.clone(),
        Atom::ShortName => {
            let name = reference.name.as_slice();
            [
                b"refs/heads/".as_slice(),
                b"refs/tags/",
                b"refs/remotes/",
                b"refs/",
            ]
            .iter()
            .filter_map(|prefix| name.strip_prefix(*prefix))
            .find(|short| {
                [
                    b"refs/".as_slice(),
                    b"refs/heads/",
                    b"refs/tags/",
                    b"refs/remotes/",
                ]
                .iter()
                .map(|p| [*p, *short].concat())
                .filter(|candidate| names.contains(candidate))
                .count()
                    == 1
            })
            .unwrap_or(name)
            .to_vec()
        }
        Atom::ObjectName => reference.id.to_string().into_bytes(),
        Atom::ObjectType => object.map_or_else(Vec::new, |o| o.kind.as_str().as_bytes().to_vec()),
        Atom::ObjectSize => object.map_or_else(Vec::new, |o| {
            number = Some(o.data.len() as i128);
            o.data.len().to_string().into_bytes()
        }),
        Atom::Subject => commit.map_or_else(
            || {
                object
                    .filter(|obj| obj.kind == ObjectKind::Tag)
                    .and_then(|obj| rgit_core::log_show::split_message(&obj.data).ok())
                    .map_or_else(Vec::new, |(_, msg)| subject(msg))
            },
            |c| subject(c.message),
        ),
        Atom::Author => commit.map_or_else(Vec::new, |c| c.author.name.to_vec()),
        Atom::AuthorEmail => {
            commit.map_or_else(Vec::new, |c| [b"<", c.author.email, b">"].concat())
        }
        Atom::Committer => commit.map_or_else(Vec::new, |c| c.committer.name.to_vec()),
        Atom::CommitterEmail => {
            commit.map_or_else(Vec::new, |c| [b"<", c.committer.email, b">"].concat())
        }
        Atom::AuthorDate | Atom::AuthorUnix | Atom::CommitterDate | Atom::CommitterUnix => commit
            .map_or_else(Vec::new, |c| {
                let person = if matches!(atom, Atom::AuthorDate | Atom::AuthorUnix) {
                    &c.author
                } else {
                    &c.committer
                };
                number = Some(i128::from(person.seconds));
                if matches!(atom, Atom::AuthorUnix | Atom::CommitterUnix) {
                    person.seconds.to_string().into_bytes()
                } else {
                    date(person, false).into_bytes()
                }
            }),
    };
    Value { bytes, number }
}

pub fn run(
    repo: &Repository,
    format: &str,
    sorts: &[String],
    count: Option<usize>,
    patterns: &[Vec<u8>],
    out: &mut impl Write,
) -> Result<()> {
    let format = parse_format(format)?;
    let keys = sorts
        .iter()
        .map(|key| {
            let descending = key.starts_with('-');
            Ok((
                Atom::parse(key.strip_prefix('-').unwrap_or(key))?,
                descending,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let atoms: Vec<_> = format
        .iter()
        .filter_map(|piece| match piece {
            Piece::Field(atom) => Some(*atom),
            Piece::Bytes(_) | Piece::Escape(_) => None,
        })
        .chain(keys.iter().map(|(key, _)| *key))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let refs = repo.scripting_refs(patterns)?;
    let names: BTreeSet<_> = if atoms.contains(&Atom::ShortName) {
        repo.scripting_refs(&[])?
            .into_iter()
            .map(|reference| reference.name)
            .collect()
    } else {
        BTreeSet::new()
    };
    let need_commit = atoms.iter().any(|atom| {
        matches!(
            atom,
            Atom::Subject
                | Atom::Author
                | Atom::AuthorEmail
                | Atom::Committer
                | Atom::CommitterEmail
                | Atom::AuthorDate
                | Atom::CommitterDate
                | Atom::AuthorUnix
                | Atom::CommitterUnix
        )
    });
    let need_object =
        need_commit || atoms.contains(&Atom::ObjectType) || atoms.contains(&Atom::ObjectSize);
    let mut reader = ObjectReader::new(repo)?;
    let mut rows = Vec::new();
    for reference in refs {
        let object = need_object
            .then(|| reader.by_id(reference.id))
            .transpose()?;
        let commit = object
            .as_ref()
            .filter(|object| need_commit && object.kind == ObjectKind::Commit)
            .map(|object| Commit::parse(&object.data, object.id.kind()))
            .transpose()?;
        let values = atoms
            .iter()
            .map(|&atom| {
                (
                    atom,
                    atom_value(atom, &reference, &names, object.as_ref(), commit.as_ref()),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        rows.push((reference.name, values));
    }
    rows.sort_by(|(left_name, left), (right_name, right)| {
        for (key, descending) in keys.iter().rev() {
            let order = left[key].compare(&right[key]);
            if order != Ordering::Equal {
                return if *descending { order.reverse() } else { order };
            }
        }
        left_name.cmp(right_name)
    });
    for (_, row) in rows
        .into_iter()
        .take(count.filter(|&n| n != 0).unwrap_or(usize::MAX))
    {
        for piece in &format {
            match piece {
                Piece::Bytes(bytes) => out.write_all(bytes)?,
                Piece::Escape(byte) => out.write_all(&[*byte])?,
                Piece::Field(atom) => out.write_all(&row[atom].bytes)?,
            }
        }
        out.write_all(b"\n")?;
    }
    Ok(())
}
