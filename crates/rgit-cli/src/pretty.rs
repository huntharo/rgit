use rgit_core::{ObjectKind, signing::Verifier};

use std::io::Write;

use rgit_core::{
    ObjectId,
    log_show::{Commit, CommitDiff, FileStat, HistoryEntry, Person, ShowObject, split_message},
};

use crate::{Result, write_entry_path, write_quoted_path};

pub enum Format<'a> {
    Oneline { abbreviate: bool },
    Short,
    Medium,
    Full,
    Raw,
    Template { text: &'a [u8], separator: bool },
}

impl<'a> Format<'a> {
    pub fn new(oneline: bool, value: Option<&'a str>) -> Result<Self> {
        Ok(match value {
            None if oneline => Self::Oneline { abbreviate: true },
            None | Some("medium") => Self::Medium,
            Some("oneline") => Self::Oneline { abbreviate: false },
            Some("short") => Self::Short,
            Some("full") => Self::Full,
            Some("raw") => Self::Raw,
            Some(value) => {
                let (value, separator) = value.strip_prefix("format:").map_or_else(
                    || (value.strip_prefix("tformat:").unwrap_or(value), false),
                    |value| (value, true),
                );
                if !value.contains('%') && !separator {
                    return Err("unrecognized log format".into());
                }
                Self::Template {
                    text: value.as_bytes(),
                    separator,
                }
            }
        })
    }

    fn separates(&self) -> bool {
        matches!(
            self,
            Self::Short
                | Self::Medium
                | Self::Full
                | Self::Raw
                | Self::Template {
                    separator: true,
                    ..
                }
        )
    }
}

pub fn history(
    out: &mut impl Write,
    entries: &[HistoryEntry],
    format: &Format<'_>,
    graph: bool,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<()> {
    let mut lanes = Vec::<ObjectId>::new();
    for (index, entry) in entries.iter().enumerate() {
        if index != 0 && format.separates() {
            if graph {
                for _ in &lanes {
                    out.write_all(b"| ")?;
                }
            }
            out.write_all(b"\n")?;
        }
        if !graph {
            metadata(out, entry, format, verifier)?;
            append_diff(out, entry, format)?;
            continue;
        }
        let position = lanes
            .iter()
            .position(|id| *id == entry.id)
            .unwrap_or_else(|| {
                lanes.push(entry.id);
                lanes.len() - 1
            });
        let old_width = lanes.len();
        let converges = entry
            .display_parents
            .iter()
            .any(|parent| lanes.contains(parent));
        lanes.remove(position);
        for (offset, &parent) in entry.display_parents.iter().enumerate() {
            if !lanes.contains(&parent) {
                lanes.insert((position + offset).min(lanes.len()), parent);
            }
        }
        let width = old_width.max(lanes.len());
        let expands = entry.display_parents.len() > 1 && lanes.len() > old_width;
        let mut message = Vec::new();
        metadata(&mut message, entry, format, verifier)?;
        append_diff(&mut message, entry, format)?;
        for (line, text) in message.split_inclusive(|&byte| byte == b'\n').enumerate() {
            for slot in 0..width {
                out.write_all(if line == 0 && slot == position {
                    b"* "
                } else if slot < if line == 0 { old_width } else { lanes.len() } {
                    b"| "
                } else {
                    b"  "
                })?;
            }
            out.write_all(text)?;
            if expands && line == 0 {
                for slot in 0..width {
                    out.write_all(if slot == position {
                        b"|\\"
                    } else if slot < old_width {
                        b"| "
                    } else {
                        b"  "
                    })?;
                }
                out.write_all(b"\n")?;
            }
        }
        if converges && lanes.len() < old_width && old_width >= 2 {
            for slot in 0..old_width {
                out.write_all(if slot == position.saturating_sub(1) {
                    b"|/"
                } else if slot >= lanes.len() {
                    b"  "
                } else {
                    b"| "
                })?;
            }
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

pub fn objects(
    out: &mut impl Write,
    objects: &[ShowObject],
    format: &Format<'_>,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<()> {
    for object in objects {
        match object {
            ShowObject::Commit(entry) => {
                metadata(out, entry, format, verifier)?;
                append_diff(out, entry, format)?;
            }
            ShowObject::Blob(bytes) => out.write_all(bytes)?,
            ShowObject::Tree { revision, entries } => {
                out.write_all(&[b"tree ".as_slice(), revision, b"\n\n"].concat())?;
                for (name, directory) in entries {
                    let path = if *directory {
                        [name.as_slice(), b"/"].concat()
                    } else {
                        name.clone()
                    };
                    write_entry_path(out, &path, false, false)?;
                }
            }
            ShowObject::Tag { data } => {
                let (headers, message) = split_message(data)?;
                let mut label = None;
                let mut tagger = None;
                for line in headers.split(|&byte| byte == b'\n') {
                    if let Some(name) = line.strip_prefix(b"tag ") {
                        label = Some(name);
                    } else if let Some(person) = line.strip_prefix(b"tagger ") {
                        tagger = Some(Person::parse(person)?);
                    }
                }
                out.write_all(
                    &[
                        b"tag ".as_slice(),
                        label.ok_or("tag is missing a name")?,
                        b"\n",
                    ]
                    .concat(),
                )?;
                crate::signing_cli::show(out, verifier, ObjectKind::Tag, data)?;
                if let Some(tagger) = tagger {
                    person(out, b"Tagger: ", &tagger)?;
                    writeln!(out, "Date:   {}", date(&tagger, false))?;
                }
                if !message.is_empty() {
                    out.write_all(b"\n")?;
                    out.write_all(message)?;
                    if !message.ends_with(b"\n") {
                        out.write_all(b"\n")?;
                    }
                }
                out.write_all(b"\n")?;
            }
        }
    }
    Ok(())
}

fn metadata(
    out: &mut impl Write,
    entry: &HistoryEntry,
    format: &Format<'_>,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<()> {
    let commit = Commit::parse(&entry.data, entry.id.kind())?;
    let subject = subject(commit.message);
    match format {
        Format::Oneline { abbreviate } => {
            if *abbreviate {
                write!(out, "{}", entry.abbreviation)?;
            } else {
                write!(out, "{}", entry.id)?;
            }
            decorate(out, entry, true)?;
            let mut signature = Vec::new();
            crate::signing_cli::show(&mut signature, verifier, ObjectKind::Commit, &entry.data)?;
            if !signature.is_empty() {
                out.write_all(b" ")?;
                out.write_all(&signature)?;
                if !subject.is_empty() {
                    out.write_all(&subject)?;
                    out.write_all(b"\n")?;
                }
                return Ok(());
            }
            if !subject.is_empty() {
                out.write_all(b" ")?;
                out.write_all(&subject)?;
            }
            out.write_all(b"\n")?;
        }
        Format::Template { text, separator } => {
            crate::signing_cli::show(out, verifier, ObjectKind::Commit, &entry.data)?;
            template(out, text, entry, &commit, &subject)?;
            if !separator {
                out.write_all(b"\n")?;
            }
        }
        other => {
            write!(out, "commit {}", entry.id)?;
            decorate(out, entry, true)?;
            writeln!(out)?;
            crate::signing_cli::show(out, verifier, ObjectKind::Commit, &entry.data)?;
            if matches!(other, Format::Raw) {
                out.write_all(split_message(&entry.data)?.0)?;
            } else {
                if commit.parents.len() > 1 {
                    out.write_all(b"Merge:")?;
                    for parent in &commit.parents {
                        write!(out, " {}", &parent.to_string()[..7])?;
                    }
                    out.write_all(b"\n")?;
                }
                person(out, b"Author: ", &commit.author)?;
                if matches!(other, Format::Full) {
                    person(out, b"Commit: ", &commit.committer)?;
                } else if matches!(other, Format::Medium) {
                    writeln!(out, "Date:   {}", date(&commit.author, false))?;
                }
            }
            if !commit.message.trim_ascii().is_empty() {
                out.write_all(b"\n")?;
                let message = if matches!(other, Format::Short) {
                    subject.as_slice()
                } else {
                    commit.message.trim_ascii_end()
                };
                for line in message.split(|&byte| byte == b'\n') {
                    out.write_all(b"    ")?;
                    out.write_all(line)?;
                    out.write_all(b"\n")?;
                }
            }
        }
    }
    Ok(())
}

fn person(out: &mut impl Write, label: &[u8], person: &Person<'_>) -> Result<()> {
    out.write_all(&[label, person.name, b" <", person.email, b">\n"].concat())?;
    Ok(())
}

pub(crate) use rgit_core::log_show::commit_subject as subject;

fn decorate(out: &mut impl Write, entry: &HistoryEntry, wrapped: bool) -> Result<()> {
    if !entry.decorations.is_empty() {
        if wrapped {
            out.write_all(b" (")?;
        }
        for (i, name) in entry.decorations.iter().enumerate() {
            if i != 0 {
                out.write_all(b", ")?;
            }
            out.write_all(name)?;
        }
        if wrapped {
            out.write_all(b")")?;
        }
    }
    Ok(())
}

fn template(
    out: &mut impl Write,
    mut text: &[u8],
    entry: &HistoryEntry,
    commit: &Commit<'_>,
    subject: &[u8],
) -> Result<()> {
    while let Some(position) = text.iter().position(|&byte| byte == b'%') {
        out.write_all(&text[..position])?;
        let token = &text[position + 1..];
        let length = match token {
            [b'H', ..] => {
                write!(out, "{}", entry.id)?;
                1
            }
            [b'h', ..] => {
                out.write_all(entry.abbreviation.as_bytes())?;
                1
            }
            [token @ (b'd' | b'D'), ..] => {
                decorate(out, entry, *token == b'd')?;
                1
            }
            [b's', ..] => {
                out.write_all(subject)?;
                1
            }
            [b'a', b'n', ..] => {
                out.write_all(commit.author.name)?;
                2
            }
            [b'a', b'e', ..] => {
                out.write_all(commit.author.email)?;
                2
            }
            [b'a', b't', ..] => {
                write!(out, "{}", commit.author.seconds)?;
                2
            }
            [b'a', b'i', ..] => {
                write!(out, "{}", date(&commit.author, true))?;
                2
            }
            [b'P', ..] => {
                for (index, parent) in commit.parents.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b" ")?;
                    }
                    write!(out, "{parent}")?;
                }
                1
            }
            [b'B', ..] => {
                out.write_all(commit.message)?;
                1
            }
            [b'%', ..] => {
                out.write_all(b"%")?;
                1
            }
            [b'n', ..] => {
                out.write_all(b"\n")?;
                1
            }
            _ => {
                out.write_all(b"%")?;
                0
            }
        };
        text = &token[length..];
    }
    out.write_all(text)?;
    Ok(())
}

pub(crate) fn date(person: &Person<'_>, iso: bool) -> String {
    let zone = person.zone.as_bytes();
    let offset = person.zone[1..].parse::<i64>().unwrap_or_default();
    let offset = (offset / 100 * 60 + offset % 100) * if zone[0] == b'-' { -60 } else { 60 };
    let stamp = person.seconds.saturating_add(offset);
    let days = stamp.div_euclid(86400);
    let clock = stamp.rem_euclid(86400);
    let clock = format!(
        "{:02}:{:02}:{:02}",
        clock / 3600,
        clock % 3600 / 60,
        clock % 60
    );
    let (year, month, day) = civil_date(days);
    if iso {
        format!("{year:04}-{month:02}-{day:02} {clock} {}", person.zone)
    } else {
        let weekday =
            ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][(days + 4).rem_euclid(7) as usize];
        let month = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][(month - 1) as usize];
        format!("{weekday} {month} {day} {clock} {year} {}", person.zone)
    }
}

// Gregorian civil date, using a 400-year cycle starting in March.
fn civil_date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let within = days.rem_euclid(146_097);
    let year = (within - within / 1460 + within / 36524 - within / 146096) / 365;
    let ordinal = within - (365 * year + year / 4 - year / 100);
    let march_month = (5 * ordinal + 2) / 153;
    let day = ordinal - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    (year + era * 400 + i64::from(month < 3), month, day)
}

fn append_diff(out: &mut impl Write, entry: &HistoryEntry, format: &Format<'_>) -> Result<()> {
    let changes = &entry.diff;
    let patch = !changes.patch.is_empty();
    let stat = !changes.stats.is_empty();
    if (patch || stat || !entry.files.is_empty()) && !matches!(format, Format::Oneline { .. }) {
        out.write_all(b"\n")?;
    }
    for change in &entry.files {
        if entry.name_status {
            out.write_all(&[change.status])?;
            if let Some(before) = &change.before {
                write!(out, "{:03}", change.score)?;
                out.write_all(b"\t")?;
                write_quoted_path(out, before, false, false)?;
            }
            out.write_all(b"\t")?;
        }
        write_entry_path(out, &change.path, false, false)?;
    }
    diff(out, changes)
}

pub fn diff(out: &mut impl Write, changes: &CommitDiff) -> Result<()> {
    out.write_all(&changes.patch)?;
    if changes.stats.is_empty() {
        return Ok(());
    }
    let mut paths = Vec::new();
    for stat in &changes.stats {
        let mut path = Vec::new();
        write_entry_path(&mut path, &stat.path, false, false)?;
        path.pop();
        paths.push(path);
    }
    let name_width = paths.iter().map(Vec::len).max().unwrap_or_default();
    let num_width = changes
        .stats
        .iter()
        .map(|stat| {
            if stat.binary_sizes.is_some() {
                3
            } else {
                (stat.insertions + stat.deletions).to_string().len()
            }
        })
        .max()
        .unwrap_or(1);
    for (path, stat) in paths.iter().zip(&changes.stats) {
        out.write_all(b" ")?;
        out.write_all(path)?;
        write!(out, "{:width$} |", "", width = name_width - path.len())?;
        if let Some((old, new)) = stat.binary_sizes {
            writeln!(out, " Bin {old} -> {new} bytes")?;
        } else {
            let count = stat.insertions + stat.deletions;
            write!(out, " {count:>num_width$}")?;
            if count != 0 {
                let cap = 80usize.saturating_sub(name_width + num_width + 5).max(2);
                let plus = if count <= cap {
                    stat.insertions
                } else {
                    (stat.insertions * cap / count).max(usize::from(stat.insertions != 0))
                };
                let minus = if count <= cap {
                    stat.deletions
                } else {
                    (cap - plus).max(usize::from(stat.deletions != 0))
                };
                write!(out, " {}{}", "+".repeat(plus), "-".repeat(minus))?;
            }
            out.write_all(b"\n")?;
        }
    }
    let total = |key: fn(&FileStat) -> usize| changes.stats.iter().map(key).sum::<usize>();
    let (files, added, deleted) = (
        changes.stats.len(),
        total(|row| row.insertions),
        total(|row| row.deletions),
    );
    write!(
        out,
        " {files} {} changed",
        if files == 1 { "file" } else { "files" }
    )?;
    if added != 0 {
        write!(
            out,
            ", {added} insertion{}(+)",
            if added == 1 { "" } else { "s" }
        )?;
    }
    if deleted != 0 {
        write!(
            out,
            ", {deleted} deletion{}(-)",
            if deleted == 1 { "" } else { "s" }
        )?;
    }
    if added == 0 && deleted == 0 {
        out.write_all(b", 0 insertions(+), 0 deletions(-)")?;
    }
    out.write_all(b"\n")?;
    Ok(())
}
