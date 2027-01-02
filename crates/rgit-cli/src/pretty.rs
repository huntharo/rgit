use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    io::Write,
    path::Path,
};

use clap::Args;
use rgit_core::{
    ObjectId, ObjectKind, Repository,
    date_format::Date,
    log_show::{
        Abbreviations, Commit, CommitDiff, Decorate, DecorationKind, Encoding, FileStat,
        HistoryEntry, Person, ShowObject, split_message, subject_lines, trim_line,
    },
    mailmap::Mailmap,
    plumbing::ObjectReader,
    signing::Verifier,
};

use crate::{
    Result,
    log_graph::Graph,
    signing_cli,
    terminal::{self, Color, ColorArgs},
    write_entry_path, write_quoted_path,
};

// Split into sibling flattened groups so Log/Show/PrettyArgs stay well within
// the 256 KiB parser stack budget on x86_64 Linux debug builds.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct PrettyArgs {
    #[command(flatten)]
    format: PrettyFormat,
    #[command(flatten)]
    display: PrettyDisplay,
    #[command(flatten)]
    color: ColorArgs,
}

impl PrettyArgs {
    pub(crate) fn is_oneline(&self) -> bool {
        self.format.oneline
    }

    pub(crate) fn set_oneline(&mut self) {
        self.format.oneline = true;
    }

    pub(crate) fn push_format(&mut self, value: String) {
        self.format.format.push(value);
    }

    pub(crate) fn last_format_is_separated_template(&self) -> bool {
        self.format
            .format
            .last()
            .is_some_and(|spec| spec.starts_with("format:"))
    }

    pub(crate) fn fast_parse_color(&mut self, flag: &str) -> bool {
        self.color.fast_parse_flag(flag)
    }

    pub(crate) fn is_plain_oneline(&self) -> bool {
        self.format.oneline
            && self.format.format.iter().all(|spec| spec == "oneline")
            && self.format.date.is_none()
            && self.format.expand_tabs.is_none()
    }

    pub(crate) fn encoding_arg(&self) -> Option<&str> {
        self.format.encoding.as_deref()
    }

    pub(crate) fn no_abbrev_commit(&self) -> bool {
        self.display.no_abbrev_commit
    }

    pub(crate) fn explicit_color(&self) -> &ColorArgs {
        &self.color
    }

    pub(crate) fn no_mailmap(&self) -> bool {
        self.display.no_mailmap
    }
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct PrettyFormat {
    #[arg(long)]
    oneline: bool,
    #[arg(long, visible_alias = "pretty", num_args = 0..=1, require_equals = true, default_missing_value = "medium", action = clap::ArgAction::Append)]
    format: Vec<String>,
    #[arg(long)]
    date: Option<String>,
    #[arg(long)]
    encoding: Option<String>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "8", overrides_with = "no_expand_tabs")]
    expand_tabs: Option<u16>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct PrettyDisplay {
    #[arg(long, overrides_with = "expand_tabs")]
    no_expand_tabs: bool,
    #[arg(long, num_args = 0..=1, require_equals = true,
          value_parser = crate::history_cli::abbreviation, overrides_with = "abbrev")]
    abbrev: Option<usize>,
    #[arg(long)]
    no_abbrev_commit: bool,
    #[arg(long, visible_alias = "use-mailmap", overrides_with = "no_mailmap")]
    mailmap: bool,
    #[arg(long, visible_alias = "no-use-mailmap", overrides_with = "mailmap")]
    no_mailmap: bool,
}

#[derive(Clone, Copy)]
enum Layout<'a> {
    Oneline,
    Short,
    Medium,
    Full,
    Fuller,
    Raw,
    Reference,
    Template { text: &'a [u8], terminator: bool },
}

pub(crate) struct LogDirstat {
    pub(crate) mode: crate::diff_cli::Dirstat,
    pub(crate) show_stat: bool,
}

pub(crate) struct Format<'a> {
    pub(crate) dirstat: Option<Box<LogDirstat>>,
    layout: Layout<'a>,
    date: Date<'a>,
    date_selected: bool,
    trailers: Option<rgit_core::trailers::Config>,
    encoding: Encoding,
    tab_width: usize,
    abbreviate_header: bool,
    abbreviation: Option<usize>,
    color: Color,
    color_enabled: bool,
    pub(crate) patch_color: bool,
    pub(crate) moved: rgit_core::diff_options::moved::ColorMoved,
    pub(crate) show_parents: bool,
    children: HashMap<ObjectId, Vec<ObjectId>>,
    decoration_colors: DecorationColors,
    terminal: bool,
    repo: &'a Repository,
    mailmap: Mailmap,
    canonical: Option<Mailmap>,
    descriptions: RefCell<Option<Box<rgit_core::describe::PrettyDescribe<'a>>>>,
    short_ids: RefCell<HashMap<ObjectId, String>>,
    abbreviation_view: RefCell<Option<Abbreviations>>,
    notes: Option<NotesDisplay<'a>>,
    signature_context: Option<(std::path::PathBuf, Vec<OsString>)>,
}

/// Requirements for streaming a graph-only `--format` template directly from
/// commit-graph rows without inflating commit objects.
#[derive(Clone, Copy)]
pub(crate) struct GraphOnlyPlan {
    pub(crate) needs_tree: bool,
    pub(crate) needs_parents: bool,
    pub(crate) needs_abbrev: bool,
}

impl Format<'_> {
    /// True when this format renders every commit as exact `<full-oid>\n` with
    /// no notes, decorations, source/mark prefixes, signatures, or trailers.
    #[allow(dead_code)]
    pub(crate) fn is_pure_full_hash(&self) -> bool {
        self.notes.is_none()
            && self.dirstat.is_none()
            && !self.show_parents
            && self.children.is_empty()
            && matches!(
                self.layout,
                Layout::Template {
                    text: b"%H",
                    terminator: true,
                }
            )
    }

    /// Returns a [`GraphOnlyPlan`] when every placeholder in this template can
    /// be satisfied directly from commit-graph rows (`%H`, `%h`, `%P`, `%p`,
    /// `%T`, `%t`, `%ct`, `%m`, literals, `%n`, `%%`, `%xNN`, `%C(...)`) with
    /// no commit object inflation or `HistoryEntry` buffering.
    pub(crate) fn graph_only_plan(&self) -> Option<GraphOnlyPlan> {
        if self.notes.is_some()
            || self.dirstat.is_some()
            || self.show_parents
            || !self.children.is_empty()
        {
            return None;
        }
        let Layout::Template { mut text, .. } = self.layout else {
            return None;
        };
        let mut plan = GraphOnlyPlan {
            needs_tree: false,
            needs_parents: false,
            needs_abbrev: false,
        };
        while let Some(pos) = text.iter().position(|&b| b == b'%') {
            let token = &text[pos + 1..];
            if Padding::parse(token).is_some() {
                return None;
            }
            let len = match token {
                [b'H', ..] => 1,
                [b'h', ..] => {
                    plan.needs_abbrev = true;
                    1
                }
                [b'T', ..] => {
                    plan.needs_tree = true;
                    1
                }
                [b't', ..] => {
                    plan.needs_tree = true;
                    plan.needs_abbrev = true;
                    1
                }
                [b'P', ..] => {
                    plan.needs_parents = true;
                    1
                }
                [b'p', ..] => {
                    plan.needs_parents = true;
                    plan.needs_abbrev = true;
                    1
                }
                [b'm' | b'n' | b'%', ..] => 1,
                [b'c', b't', ..] => 2,
                [b'x', high, low, ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => 3,
                [b'C', rest @ ..] => {
                    if let Some(spec) = rest.strip_prefix(b"(")
                        && let Some(end) = spec.iter().position(|&b| b == b')')
                    {
                        end + 3
                    } else {
                        let name = [b"red".as_slice(), b"green", b"blue", b"reset"]
                            .into_iter()
                            .find(|name| rest.starts_with(name))?;
                        name.len() + 1
                    }
                }
                _ => return None,
            };
            text = &token[len..];
        }
        Some(plan)
    }

    /// Render one [`rgit_core::history_filter::GraphLogRow`] into `out` using
    /// the compiled graph-only template without inflating any commit object.
    pub(crate) fn render_graph_row(
        &self,
        out: &mut Vec<u8>,
        row: &rgit_core::history_filter::GraphLogRow<'_>,
        abbrev: &mut Option<Abbreviations>,
        first: bool,
    ) -> Result<()> {
        let Layout::Template {
            mut text,
            terminator,
        } = self.layout
        else {
            return Err("render_graph_row requires template layout".into());
        };
        if !first && !terminator {
            out.push(b'\n');
        }
        let mut automatic = false;
        while let Some(pos) = text.iter().position(|&b| b == b'%') {
            out.extend_from_slice(&text[..pos]);
            let token = &text[pos + 1..];
            let len = match token {
                [token @ (b'H' | b'h'), ..] => {
                    if automatic {
                        out.extend_from_slice(b"\x1b[33m");
                    }
                    if *token == b'H' {
                        write_oid_hex(out, row.id);
                    } else {
                        let view = match abbrev {
                            Some(v) => v,
                            None => abbrev.insert(self.repo.abbreviations(self.abbreviation)?),
                        };
                        view.abbreviate_into(row.id, out)?;
                    }
                    if automatic {
                        out.extend_from_slice(b"\x1b[m");
                    }
                    1
                }
                [b'T', ..] => {
                    if let Some(tree) = row.tree {
                        write_oid_hex(out, tree);
                    }
                    1
                }
                [b't', ..] => {
                    if let Some(tree) = row.tree {
                        let view = match abbrev {
                            Some(v) => v,
                            None => abbrev.insert(self.repo.abbreviations(self.abbreviation)?),
                        };
                        view.abbreviate_into(tree, out)?;
                    }
                    1
                }
                [token @ (b'P' | b'p'), ..] => {
                    for (index, &parent) in row.parents.iter().enumerate() {
                        if index > 0 {
                            out.push(b' ');
                        }
                        if *token == b'P' {
                            write_oid_hex(out, parent);
                        } else {
                            let view = match abbrev {
                                Some(v) => v,
                                None => abbrev.insert(self.repo.abbreviations(self.abbreviation)?),
                            };
                            view.abbreviate_into(parent, out)?;
                        }
                    }
                    1
                }
                [b'm', ..] => {
                    out.push(row.mark.unwrap_or(b'>'));
                    1
                }
                [b'c', b't', ..] => {
                    write!(out, "{}", row.committer_time)?;
                    2
                }
                [b'C', rest @ ..] => {
                    if let Some(spec) = rest.strip_prefix(b"(")
                        && let Some(end) = spec.iter().position(|&b| b == b')')
                    {
                        automatic = &spec[..end] == b"auto" && self.color_enabled(b"auto");
                        color(out, &spec[..end], self)?;
                        end + 3
                    } else if let Some(name) = [b"red".as_slice(), b"green", b"blue", b"reset"]
                        .into_iter()
                        .find(|name| rest.starts_with(name))
                    {
                        automatic = false;
                        color(out, name, self)?;
                        name.len() + 1
                    } else {
                        out.push(b'%');
                        0
                    }
                }
                [b'x', high, low, ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                    let nibble = |byte: u8| {
                        if byte.is_ascii_digit() {
                            byte - b'0'
                        } else {
                            byte.to_ascii_lowercase() - b'a' + 10
                        }
                    };
                    out.push(nibble(*high) * 16 + nibble(*low));
                    3
                }
                [b'%', ..] => {
                    out.push(b'%');
                    1
                }
                [b'n', ..] => {
                    out.push(b'\n');
                    1
                }
                _ => {
                    out.push(b'%');
                    0
                }
            };
            text = &token[len..];
        }
        out.extend_from_slice(text);
        if terminator {
            out.push(b'\n');
        }
        Ok(())
    }
}

#[inline]
fn write_oid_hex(out: &mut Vec<u8>, id: ObjectId) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let raw = id.as_slice();
    let mut hex = [0u8; 64];
    for (i, &b) in raw.iter().enumerate() {
        hex[2 * i] = HEX[(b >> 4) as usize];
        hex[2 * i + 1] = HEX[(b & 0x0f) as usize];
    }
    out.extend_from_slice(&hex[..raw.len() * 2]);
}

pub(crate) fn validated_format(values: &[String]) -> Result<Option<&str>> {
    for value in values {
        layout(Some(value), false)?;
    }
    Ok(values.last().map(String::as_str))
}

fn layout(value: Option<&str>, oneline: bool) -> Result<Layout<'_>> {
    let layout = match value {
        None if oneline => Layout::Oneline,
        None | Some("medium") => Layout::Medium,
        Some("oneline") => Layout::Oneline,
        Some("short") => Layout::Short,
        Some("full") => Layout::Full,
        Some("fuller") => Layout::Fuller,
        Some("raw") => Layout::Raw,
        Some("reference") => Layout::Reference,
        Some(value) => {
            let (text, terminator) = if let Some(value) = value.strip_prefix("format:") {
                (value, false)
            } else if let Some(value) = value.strip_prefix("tformat:") {
                (value, true)
            } else if value.contains('%') || value.is_empty() {
                (value, !value.is_empty())
            } else {
                return Err(format!("unrecognized log format '{value}'").into());
            };
            Layout::Template {
                text: text.as_bytes(),
                terminator,
            }
        }
    };
    Ok(layout)
}

impl PrettyArgs {
    pub(crate) fn abbrev(&self) -> Option<usize> {
        self.display.abbrev
    }

    pub(crate) fn with_format(format: String) -> Self {
        Self {
            format: PrettyFormat {
                format: vec![format],
                ..Default::default()
            },
            ..Default::default()
        }
    }
    pub(crate) fn for_reflog(formats: Vec<String>, oneline: bool, date: Option<String>) -> Self {
        Self {
            format: PrettyFormat {
                date,
                oneline: oneline || formats.is_empty(),
                format: formats,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub(crate) fn format<'a>(
        &'a self,
        repo: &'a Repository,
        directory: &Path,
        overrides: &[OsString],
        filter_identity: bool,
    ) -> Result<Format<'a>> {
        let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
        self.format_with_settings(repo, directory, overrides, filter_identity, &settings)
    }

    pub(crate) fn format_with_settings<'a>(
        &'a self,
        repo: &'a Repository,
        directory: &Path,
        overrides: &[OsString],
        filter_identity: bool,
        settings: &[rgit_core::store::config_stack::Setting],
    ) -> Result<Format<'a>> {
        let layout = layout(validated_format(&self.format.format)?, self.format.oneline)?;
        let enabled = if self.display.no_mailmap {
            Some(false)
        } else if self.display.mailmap {
            Some(true)
        } else {
            None
        };
        let identities = filter_identity
            || matches!(
                layout,
                Layout::Short | Layout::Medium | Layout::Full | Layout::Fuller
            );
        let mailmap =
            Mailmap::from_settings(repo, settings, enabled, Some(b"log.mailmap"), identities)?;
        let canonical = if matches!(layout, Layout::Template { text, .. } if text.windows(3).any(|bytes| matches!(bytes, b"%aN" | b"%aE" | b"%cN" | b"%cE" | b"%aL" | b"%cL")))
        {
            Some(Mailmap::from_settings(
                repo,
                settings,
                Some(true),
                None,
                true,
            )?)
        } else {
            None
        };
        crate::metadata_cli::report_mailmap_link(&mailmap);
        if let Some(map) = &canonical {
            crate::metadata_cli::report_mailmap_link(map);
        }
        let configured = |name| {
            crate::external_git::setting(settings, b"i18n", None, name)
                .and_then(|s| s.entry.value.as_deref())
        };
        let encoding = Encoding::parse(
            self.format
                .encoding
                .as_deref()
                .map(str::as_bytes)
                .or_else(|| configured(b"logoutputencoding"))
                .or_else(|| configured(b"commitencoding"))
                .unwrap_or(b"UTF-8"),
        )?;
        let tab_width = if self.display.no_expand_tabs {
            0
        } else {
            self.format.expand_tabs.unwrap_or(
                if matches!(layout, Layout::Medium | Layout::Full | Layout::Fuller) {
                    8
                } else {
                    0
                },
            ) as usize
        };
        let slot = |name: &[u8], default: &[u8]| {
            crate::external_git::setting(settings, b"color", Some(b"decorate"), name)
                .and_then(|setting| setting.entry.value.as_deref())
                .and_then(rgit_core::store::config_query::color)
                .unwrap_or_else(|| default.to_vec())
        };
        Ok(Format {
            dirstat: None,
            layout,
            decoration_colors: DecorationColors {
                head: slot(b"head", b"\x1b[1;36m"),
                branch: slot(b"branch", b"\x1b[1;32m"),
                remote: slot(b"remotebranch", b"\x1b[1;31m"),
                tag: slot(b"tag", b"\x1b[1;33m"),
                stash: slot(b"stash", b"\x1b[1;35m"),
            },
            encoding,
            tab_width,
            mailmap,
            canonical,
            date: Date::parse(self.format.date.as_deref())?,
            date_selected: self.format.date.is_some(),
            trailers: if matches!(layout, Layout::Template { text, .. } if text.windows(b"%(trailers".len()).any(|s| s == b"%(trailers"))
            {
                Some(rgit_core::trailers::Config::load(
                    Some(repo),
                    directory,
                    overrides,
                )?)
            } else {
                None
            },
            abbreviate_header: self.format.oneline && !self.display.no_abbrev_commit,
            abbreviation: self.display.abbrev,
            color: self.color.mode_from_settings(b"ui", settings)?,
            color_enabled: self.color.mode_from_settings(b"ui", settings)?.enabled(),
            show_parents: false,
            children: HashMap::new(),
            moved: crate::external_git::setting(settings, b"diff", None, b"colormoved")
                .map(|s| {
                    rgit_core::diff_options::moved::ColorMoved::parse(
                        s.entry.value.as_deref().unwrap_or(b"true"),
                    )
                })
                .transpose()?
                .unwrap_or_default(),
            patch_color: self.color.mode_from_settings(b"diff", settings)?.enabled(),
            terminal: terminal::is_terminal(),
            repo,
            descriptions: RefCell::default(),
            short_ids: RefCell::new(HashMap::new()),
            abbreviation_view: RefCell::new(None),
            notes: None,
            signature_context: matches!(
                layout,
                Layout::Template { text, .. }
                    if text.windows(3).any(|w| {
                        w[0] == b'%'
                            && w[1] == b'G'
                            && matches!(w[2], b'?' | b'G' | b'S' | b'K' | b'F' | b'P' | b'T')
                    })
            )
            .then(|| (directory.to_path_buf(), overrides.to_vec())),
        })
    }
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct NotesArgs {
    #[arg(long, visible_alias = "show-notes", overrides_with = "no_notes", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    notes: Vec<OsString>,
    #[arg(long, overrides_with = "notes")]
    no_notes: bool,
}

impl NotesArgs {
    pub(crate) fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }
}

struct NotesDisplay<'a> {
    maps: Vec<(Vec<u8>, BTreeMap<ObjectId, ObjectId>)>,
    objects: RefCell<ObjectReader<'a>>,
}

impl<'a> Format<'a> {
    pub(crate) fn load_notes(
        &mut self,
        args: &NotesArgs,
        pretty: &PrettyArgs,
        directory: &Path,
        overrides: &[OsString],
    ) -> Result<()> {
        let template = matches!(self.layout, Layout::Template { text, .. } if text.windows(2).any(|pair| pair == b"%N"));
        let implicit = !pretty.format.oneline && pretty.format.format.is_empty();
        if args.no_notes || (args.notes.is_empty() && !implicit && !template) {
            return Ok(());
        }
        let settings = crate::external_git::settings(directory, Some(self.repo), overrides)?;
        let defaults = args.notes.is_empty() || args.notes.iter().any(|name| name.is_empty());
        let mut refs = Vec::new();
        if defaults {
            refs.push(crate::plumbing_cli::selected_notes_ref(
                self.repo, None, &settings,
            )?);
            if let Some(configured) = rgit_core::environment::var_os("GIT_NOTES_DISPLAY_REF") {
                self.repo.add_notes_display_refs(
                    &mut refs,
                    configured.as_encoded_bytes().split(|&byte| byte == b':'),
                )?;
            } else {
                self.repo.add_notes_display_refs(
                    &mut refs,
                    settings.iter().filter_map(|setting| {
                        let entry = &setting.entry;
                        (entry.section.as_ref() == b"notes"
                            && entry.subsection.is_none()
                            && entry.name == b"displayref")
                            .then_some(entry.value.as_deref())
                            .flatten()
                    }),
                )?;
            }
        }
        self.repo.add_notes_display_refs(
            &mut refs,
            args.notes
                .iter()
                .filter(|arg| !arg.is_empty())
                .map(|arg| arg.as_encoded_bytes()),
        )?;
        let maps = refs
            .into_iter()
            .map(|name| Ok((name.clone(), self.repo.notes_list(&name)?)))
            .collect::<Result<_>>()?;
        self.notes = Some(NotesDisplay {
            maps,
            objects: RefCell::new(ObjectReader::new(self.repo)?),
        });
        Ok(())
    }
}

impl NotesDisplay<'_> {
    fn write(&self, out: &mut impl Write, id: ObjectId, formatted: bool) -> Result<()> {
        let mut first = true;
        for (name, map) in &self.maps {
            let Some(&blob) = map.get(&id) else { continue };
            let note = self.objects.borrow_mut().by_id(blob)?;
            if note.kind != ObjectKind::Blob {
                return Err("note object is not a blob".into());
            }
            if !formatted {
                out.write_all(&note.data)?;
                continue;
            }
            if !first {
                out.write_all(b"\n")?;
            }
            first = false;
            if name == b"refs/notes/commits" {
                out.write_all(b"Notes:\n")?;
            } else {
                out.write_all(b"Notes (")?;
                out.write_all(name.strip_prefix(b"refs/notes/").unwrap_or(name))?;
                out.write_all(b"):\n")?;
            }
            for line in note.data.split_inclusive(|&byte| byte == b'\n') {
                out.write_all(b"    ")?;
                out.write_all(line)?;
                if !line.ends_with(b"\n") {
                    out.write_all(b"\n")?;
                }
            }
        }
        Ok(())
    }
}

impl Format<'_> {
    pub(crate) fn mailmap(&self) -> &Mailmap {
        &self.mailmap
    }

    fn canonical(&self) -> &Mailmap {
        self.canonical.as_ref().unwrap_or(&self.mailmap)
    }

    pub(crate) fn decorations(&self, requested: Decorate) -> Decorate {
        // Explicit %d and %D work even when the automatic header decorations are off.
        if requested == Decorate::No
            && let Layout::Template { text, .. } = self.layout
            && text.windows(2).any(|pair| matches!(pair, b"%d" | b"%D"))
        {
            Decorate::Short
        } else {
            requested
        }
    }

    pub(crate) fn index_children(&mut self, entries: &[HistoryEntry]) {
        for child in entries.iter().rev() {
            for parent in &child.display_parents {
                let children = self.children.entry(*parent).or_default();
                if children.last() != Some(&child.id) {
                    children.push(child.id);
                }
            }
        }
    }
    fn short(&self, id: ObjectId) -> Result<String> {
        let mut known = self.short_ids.borrow_mut();
        if let Some(short) = known.get(&id) {
            return Ok(short.clone());
        }
        let mut view = self.abbreviation_view.borrow_mut();
        if view.is_none() {
            *view = Some(self.repo.abbreviations(self.abbreviation)?);
        }
        let short = view
            .as_mut()
            .ok_or("missing abbreviation view")?
            .abbreviate(id)?;
        known.insert(id, short.clone());
        Ok(short)
    }

    pub(crate) fn is_oneline(&self) -> bool {
        matches!(self.layout, Layout::Oneline)
    }

    pub(crate) fn separates(&self) -> bool {
        matches!(
            self.layout,
            Layout::Short | Layout::Medium | Layout::Full | Layout::Fuller | Layout::Raw
        )
    }

    fn color_enabled(&self, mode: &[u8]) -> bool {
        self.color != Color::Never
            && (mode == b"always" || self.color == Color::Always || self.terminal)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum StatFormat {
    #[default]
    Full,
    Numstat,
    Short,
}

pub(crate) fn history(
    out: &mut impl Write,
    entries: &[HistoryEntry],
    format: &Format<'_>,
    graph: bool,
    stats: StatFormat,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<()> {
    let mut lanes = Graph::default();
    let mut padding = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if graph && !entry.skipped_graph_rows.is_empty() {
            for (id, parents) in &entry.skipped_graph_rows {
                lanes.advance(*id, parents);
            }
            out.write_all(b"...\n")?;
        }
        let row = graph.then(|| {
            if entry.diff.from_parent.is_some() && index > 0 && entries[index - 1].id == entry.id {
                // The first section already advanced all merge lanes.
                return crate::log_graph::Row {
                    above: padding.clone(),
                    expand: Vec::new(),
                    commit: padding.clone(),
                    transitions: Vec::new(),
                    padding: padding.clone(),
                };
            }
            let parents = entry.graph_parents.as_deref();
            let row = lanes.advance(entry.id, parents.unwrap_or(&entry.display_parents));
            if entry.diff.from_parent.is_some() {
                padding.clone_from(&row.padding);
            }
            row
        });
        if index != 0 && format.separates() {
            if let Some(row) = &row {
                out.write_all(&row.above)?;
            }
            out.write_all(b"\n")?;
        }
        let mut message = Vec::new();
        metadata(
            &mut message,
            entry,
            format,
            verifier,
            None,
            row.as_ref().map_or(0, |row| columns_of_field(&row.commit)),
        )?;
        if let Some(notes) = &format.notes
            && !matches!(format.layout, Layout::Template { .. })
            && notes
                .maps
                .iter()
                .any(|(_, notes)| notes.contains_key(&entry.id))
        {
            if !matches!(format.layout, Layout::Oneline) {
                message.push(b'\n');
            }
            notes.write(&mut message, entry.id, true)?;
            if matches!(format.layout, Layout::Oneline)
                && entry.diff.patch.is_empty()
                && entry.diff.stats.is_empty()
                && entry.files.is_empty()
            {
                message.push(b'\n');
            }
        }
        let separated_template = matches!(
            format.layout,
            Layout::Template {
                terminator: false,
                ..
            }
        );
        // Draw remaining merge transitions before the first diff line.
        if entry.diff.from_parent.is_some()
            && let Some(row) = &row
        {
            let used = message
                .iter()
                .filter(|&&c| c == b'\n')
                .count()
                .saturating_sub(1);
            message.extend(std::iter::repeat_n(
                b'\n',
                row.transitions.len().saturating_sub(used),
            ));
        }
        append_diff(&mut message, entry, format, stats)?;
        let Some(row) = row else {
            out.write_all(&message)?;
            if separated_template && index + 1 < entries.len() {
                out.write_all(b"\n")?;
            }
            continue;
        };
        for expand in &row.expand {
            out.write_all(expand)?;
            out.write_all(b"\n")?;
        }
        let mut transitions = row.transitions.iter();
        out.write_all(&row.commit)?;
        let mut lines = message.split_inclusive(|&byte| byte == b'\n');
        let first = lines.next().unwrap_or_default();
        out.write_all(first)?;
        if !first.ends_with(b"\n")
            && (!separated_template || index + 1 < entries.len() || !row.transitions.is_empty())
        {
            out.write_all(b"\n")?;
        }
        for line in lines {
            out.write_all(transitions.next().unwrap_or(&row.padding))?;
            out.write_all(line)?;
            if !line.ends_with(b"\n") && index + 1 < entries.len() {
                out.write_all(b"\n")?;
            }
        }
        for transition in transitions {
            out.write_all(transition)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

struct Selector<'a> {
    full: Vec<u8>,
    short: Vec<u8>,
    person: Person<'a>,
    message: &'a [u8],
}

pub(crate) fn reflog(
    out: &mut impl Write,
    format: &Format<'_>,
    name: &rgit_core::BStr,
    options: &rgit_core::rev_list::RevListOptions,
    decoration: Option<(Decorate, &rgit_core::log_show::DecorationFilter)>,
) -> Result<()> {
    let ordinal = crate::investigation::reflog_selector(name);
    let (name, start) = ordinal.unwrap_or((name, 0));
    let mut walk = format
        .repo
        .walk_reflog(name, start, options, format.abbreviation)?;
    if let Some((style, filter)) = decoration {
        format.repo.decorate_reflog(&mut walk, style, filter)?;
    }
    for (index, record) in walk.entries.iter().enumerate() {
        if index != 0
            && (format.separates()
                || matches!(
                    format.layout,
                    Layout::Template {
                        terminator: false,
                        ..
                    }
                ))
        {
            writeln!(out)?;
        }
        let person = Person::parse(&record.row.identity)?;
        let key = if format.date_selected && ordinal.is_none() {
            format.date.render(&person)
        } else {
            record.ordinal.to_string()
        };
        let suffix = format!("@{{{key}}}");
        let selector = Selector {
            full: [walk.name.as_slice(), suffix.as_bytes()].concat(),
            short: [walk.short.as_slice(), suffix.as_bytes()].concat(),
            person,
            message: &record.row.message,
        };
        metadata(out, &record.entry, format, &mut None, Some(&selector), 0)?;
    }
    Ok(())
}

fn metadata(
    out: &mut impl Write,
    entry: &HistoryEntry,
    format: &Format<'_>,
    verifier: &mut Option<Verifier<'_>>,
    selector: Option<&Selector<'_>>,
    graph_width: usize,
) -> Result<()> {
    let mut commit = Commit::parse(&entry.data, entry.id.kind())?;
    // Git for Windows preserves stored bytes for --encoding=none even
    // in templates. Unix Git expands template fields from UTF-8 instead.
    let output = match (format.encoding, format.layout) {
        (Encoding::None, Layout::Template { .. }) if !cfg!(windows) => Encoding::Utf8,
        (encoding, _) => encoding,
    };
    let data = output.convert(commit.encoding, &entry.data);
    if let std::borrow::Cow::Owned(bytes) = &data {
        commit = Commit::parse(bytes, entry.id.kind())?;
    }
    let subject = subject(commit.message);
    match format.layout {
        Layout::Oneline => {
            if format.color_enabled {
                out.write_all(b"\x1b[33m")?;
            }
            if let Some(mark) = entry.mark {
                out.write_all(&[mark, b' '])?;
            }
            if format.abbreviate_header {
                out.write_all(entry.abbreviation.as_bytes())?;
            } else {
                write!(out, "{}", entry.id)?;
            }
            finish_header(out, entry, format)?;
            out.write_all(b" ")?;
            if let Some(selector) = selector {
                out.write_all(&selector.full)?;
                out.write_all(b": ")?;
                out.write_all(selector.message)?;
                writeln!(out)?;
                return Ok(());
            }
            let mut signature = Vec::new();
            signing_cli::show(&mut signature, verifier, ObjectKind::Commit, &entry.data)?;
            out.write_all(&signature)?;
            if !subject.is_empty() || signature.is_empty() {
                out.write_all(&subject)?;
                out.write_all(b"\n")?;
            }
        }
        Layout::Reference => {
            signing_cli::show(out, verifier, ObjectKind::Commit, &entry.data)?;
            let date = if format.date_selected {
                format.date
            } else {
                Date::Short
            };
            write!(out, "{} (", entry.abbreviation)?;
            out.write_all(&subject)?;
            writeln!(out, ", {})", date.render(&commit.author))?;
        }
        Layout::Template { text, terminator } => {
            signing_cli::show(out, verifier, ObjectKind::Commit, &entry.data)?;
            template(
                out,
                text,
                entry,
                (&commit, &subject),
                format,
                verifier,
                selector,
                graph_width,
            )?;
            if terminator {
                out.write_all(b"\n")?;
            }
        }
        other => {
            if format.color_enabled {
                out.write_all(b"\x1b[33m")?;
            }
            out.write_all(b"commit ")?;
            if let Some(mark) = entry.mark {
                out.write_all(&[mark, b' '])?;
            }
            write!(out, "{}", entry.id)?;
            finish_header(out, entry, format)?;
            out.write_all(b"\n")?;
            signing_cli::show(out, verifier, ObjectKind::Commit, &entry.data)?;
            if let Some(selector) = selector {
                out.write_all(b"Reflog: ")?;
                out.write_all(&selector.full)?;
                out.write_all(b" (")?;
                out.write_all(selector.person.name)?;
                out.write_all(b" <")?;
                out.write_all(selector.person.email)?;
                out.write_all(b">)\nReflog message: ")?;
                out.write_all(selector.message)?;
                writeln!(out)?;
            }
            if matches!(other, Layout::Raw) {
                for line in split_message(&data)?.0.split_inclusive(|b| *b == b'\n') {
                    if output == Encoding::Utf8
                        && line.starts_with(b"encoding ")
                        && commit.encoding.is_some_and(|e| Encoding::parse(e).is_ok())
                    {
                        continue;
                    }
                    out.write_all(line)?;
                }
            } else {
                let parents = &entry.display_parents;
                if parents.len() > 1 {
                    out.write_all(b"Merge:")?;
                    for &parent in parents {
                        write!(out, " {}", format.short(parent)?)?;
                    }
                    out.write_all(b"\n")?;
                }
                match other {
                    Layout::Fuller => {
                        person(
                            out,
                            b"Author:     ",
                            &format.mailmap.map_person(&commit.author),
                        )?;
                        writeln!(out, "AuthorDate: {}", format.date.render(&commit.author))?;
                        person(
                            out,
                            b"Commit:     ",
                            &format.mailmap.map_person(&commit.committer),
                        )?;
                        writeln!(out, "CommitDate: {}", format.date.render(&commit.committer))?;
                    }
                    _ => {
                        person(out, b"Author: ", &format.mailmap.map_person(&commit.author))?;
                        if matches!(other, Layout::Full) {
                            person(
                                out,
                                b"Commit: ",
                                &format.mailmap.map_person(&commit.committer),
                            )?;
                        } else if matches!(other, Layout::Medium) {
                            writeln!(out, "Date:   {}", format.date.render(&commit.author))?;
                        }
                    }
                }
            }
            let mut separate = true;
            let mut write_line = |line: &[u8]| -> Result<()> {
                if std::mem::take(&mut separate) {
                    out.write_all(b"\n")?;
                }
                out.write_all(b"    ")?;
                write_message_line(out, line, format.tab_width)?;
                Ok(out.write_all(b"\n")?)
            };
            if matches!(other, Layout::Short) {
                subject_lines(commit.message).try_for_each(write_line)?;
            } else {
                trim_line(commit.message)
                    .split(|&byte| byte == b'\n')
                    .map(trim_line)
                    .skip_while(|line| line.is_empty())
                    .try_for_each(&mut write_line)?;
            }
        }
    }
    Ok(())
}

fn write_message_line(out: &mut impl Write, line: &[u8], width: usize) -> Result<()> {
    if width == 0 || !line.contains(&b'\t') {
        out.write_all(line)?;
        return Ok(());
    }
    let mut parts = line.split(|b| *b == b'\t').peekable();
    while let Some(part) = parts.next() {
        out.write_all(part)?;
        if parts.peek().is_some() {
            let columns = rgit_core::ref_format::display_width(part);
            write!(out, "{:spaces$}", "", spaces = width - columns % width)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Alignment {
    Left,
    Right,
    Center,
}

#[derive(Clone, Copy)]
enum Truncation {
    End,
    Start,
    Middle,
}

struct Padding {
    alignment: Alignment,
    truncation: Option<Truncation>,
    columns: usize,
    absolute: bool,
}

impl Padding {
    fn parse(token: &[u8]) -> Option<(Self, usize)> {
        let (alignment, tail) = match token {
            [b'>', b'<', tail @ ..] => (Alignment::Center, tail),
            [b'<', tail @ ..] => (Alignment::Left, tail),
            [b'>', tail @ ..] => (Alignment::Right, tail),
            _ => return None,
        };
        let absolute = tail.starts_with(b"|");
        let args = tail[usize::from(absolute)..].strip_prefix(b"(")?;
        let end = args.iter().position(|&b| b == b')')?;
        let mut parts = args[..end].split(|&b| b == b',');
        let width = std::str::from_utf8(parts.next()?)
            .ok()?
            .trim_start()
            .parse::<i32>()
            .ok()?;
        if width == 0 || width.unsigned_abs() > 16384 {
            return None;
        }
        let columns = if width < 0 {
            if !absolute {
                return None;
            }
            let terminal_width = rgit_core::environment::var_os("COLUMNS")
                .and_then(|s| s.to_str()?.parse::<usize>().ok())
                .filter(|&n| n > 0)
                .unwrap_or(80);
            terminal_width
                .checked_sub(width.unsigned_abs() as usize)?
                .min(16384)
        } else {
            width as usize
        };
        let mut padding = Self {
            alignment,
            truncation: None,
            columns,
            absolute,
        };
        // Git has already set the width when a bad truncation mode
        // makes the directive literal. Leave it for the next placeholder.
        padding.truncation = match (parts.next(), parts.next()) {
            (None, None) => None,
            (Some(b"trunc"), None) => Some(Truncation::End),
            (Some(b"ltrunc"), None) => Some(Truncation::Start),
            (Some(b"mtrunc"), None) => Some(Truncation::Middle),
            _ => return Some((padding, 0)),
        };
        Some((padding, token.len() - args.len() + end + 1))
    }

    fn append(self, line: &mut Vec<u8>, field: &[u8], column: usize) {
        let columns = if self.absolute {
            self.columns.saturating_sub(column)
        } else {
            self.columns
        };
        let width = columns_of_field(field);
        if let Some(mode) = self.truncation
            && width > columns
        {
            let keep = columns.saturating_sub(2);
            let left = match mode {
                Truncation::End => keep,
                Truncation::Start => 0,
                Truncation::Middle => keep / 2,
            };
            let right = width - (keep - left);
            let mut position = 0;
            let mut replaced = false;
            // A wide glyph belongs to the column where it starts. Zero-width
            // marks and SGR sequences pass through even inside the cut.
            for (bytes, size) in cells(field) {
                if size == 0 || position < left || position >= right {
                    line.extend_from_slice(bytes);
                } else if !replaced {
                    line.extend_from_slice(b"..");
                    replaced = true;
                }
                position += size;
            }
            return;
        }
        let pad = columns.saturating_sub(width);
        let left = match self.alignment {
            Alignment::Left => 0,
            Alignment::Right => pad,
            Alignment::Center => pad / 2,
        };
        line.resize(line.len() + left, b' ');
        line.extend_from_slice(field);
        line.resize(line.len() + pad - left, b' ');
    }
}

fn columns_of_field(bytes: &[u8]) -> usize {
    if !bytes.iter().any(u8::is_ascii_control) {
        return rgit_core::ref_format::display_width(bytes);
    }
    cells(bytes).map(|(_, width)| width).sum()
}

fn cells(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8], usize)> {
    let utf8 = std::str::from_utf8(bytes).is_ok();
    std::iter::from_fn(move || {
        let first = *bytes.first()?;
        if let Some(sgr) = bytes.strip_prefix(b"\x1b[")
            && let Some(end) = sgr.iter().position(|c| !c.is_ascii_digit() && *c != b';')
            && sgr[end] == b'm'
        {
            let (sequence, rest) = bytes.split_at(end + 3);
            bytes = rest;
            return Some((sequence, 0));
        }
        let len = if utf8 {
            first.leading_ones().max(1) as usize
        } else {
            1
        };
        let (glyph, rest) = bytes.split_at(len);
        bytes = rest;
        Some((
            glyph,
            if first.is_ascii_control() {
                0
            } else {
                rgit_core::ref_format::display_width(glyph)
            },
        ))
    })
}

fn describe_atom(token: &[u8]) -> Option<(rgit_core::ref_format::DescribeAtom, usize)> {
    let rest = token.strip_prefix(b"(describe")?;
    let end = rest.iter().position(|&b| b == b')')?;
    let args = match &rest[..end] {
        [] => None,
        [b':', args @ ..] => Some(std::str::from_utf8(args).ok()?),
        _ => return None,
    };
    let atom = rgit_core::ref_format::parse_describe(args).ok()?;
    Some((atom, token.len() - rest.len() + end + 1))
}

struct SignatureInfo {
    code: u8,
    raw: Vec<u8>,
    signer: String,
    key: String,
    fingerprint: String,
    primary_fingerprint: String,
    trust: &'static str,
}

impl SignatureInfo {
    fn unsigned() -> Self {
        Self {
            code: b'N',
            raw: Vec::new(),
            signer: String::new(),
            key: String::new(),
            fingerprint: String::new(),
            primary_fingerprint: String::new(),
            trust: "undefined",
        }
    }
}

fn has_commit_signature_header(data: &[u8], kind: rgit_core::store::HashKind) -> bool {
    let header_end = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or(data.len());
    let wanted: &[u8] = match kind {
        rgit_core::store::HashKind::Sha1 => b"gpgsig ",
        rgit_core::store::HashKind::Sha256 => b"gpgsig-sha256 ",
    };
    data[..header_end]
        .split(|&b| b == b'\n')
        .any(|line| line.starts_with(wanted))
}

fn evaluate_signature(
    entry: &HistoryEntry,
    format: &Format<'_>,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<SignatureInfo> {
    if !has_commit_signature_header(&entry.data, entry.id.kind()) {
        return Ok(SignatureInfo::unsigned());
    }
    use rgit_core::signing::gpg::Trust;
    let (result, diagnostics) = if let Some(active) = verifier.as_mut() {
        (
            active.verify(ObjectKind::Commit, &entry.data),
            active.gpg_diagnostics(),
        )
    } else {
        let settings = match &format.signature_context {
            Some((dir, overrides)) => {
                crate::external_git::settings(dir, Some(format.repo), overrides)?
            }
            None => Vec::new(),
        };
        let launcher = crate::external_git::GpgLauncher {
            repo: format.repo,
            settings: &settings,
        };
        let mut local = signing_cli::verifier(
            format.repo,
            &launcher,
            rgit_core::signing::gpg::Trust::Undefined,
        )?;
        (
            local.verify(ObjectKind::Commit, &entry.data),
            local.gpg_diagnostics(),
        )
    };
    match result {
        Ok(None) => Ok(SignatureInfo::unsigned()),
        Ok(Some(verified)) => {
            let (code, trust) = match verified.trust {
                Trust::Never => (b'U', "never"),
                Trust::Undefined => (b'U', "undefined"),
                Trust::Marginal => (b'G', "marginal"),
                Trust::Fully => (b'G', "fully"),
                Trust::Ultimate => (b'G', "ultimate"),
            };
            let (fingerprint, raw) = if verified.format.is_some() {
                (verified.fingerprint, diagnostics)
            } else {
                let raw = format!(
                    "Good \"git\" signature for {} with {} key {}\n",
                    verified.principal, verified.key_type, verified.key_id
                );
                (verified.key_id.clone(), raw.into_bytes())
            };
            Ok(SignatureInfo {
                code,
                raw,
                signer: verified.principal,
                fingerprint,
                key: verified.key_id,
                primary_fingerprint: verified.primary_fingerprint,
                trust,
            })
        }
        Err(error) => {
            let message = error.to_string();
            let lower = message.to_ascii_lowercase();
            let code = if lower.contains("revoked") {
                b'R'
            } else if lower.contains("key") && lower.contains("expired") {
                b'Y'
            } else if lower.contains("expired") {
                b'X'
            } else if lower.contains("not allowed")
                || lower.contains("allowedsignersfile")
                || lower.contains("external signature verifier")
                || lower.contains("no_pubkey")
                || lower.contains("missing")
            {
                b'E'
            } else {
                b'B'
            };
            Ok(SignatureInfo {
                code,
                raw: if diagnostics.is_empty() {
                    format!("{message}\n").into_bytes()
                } else {
                    diagnostics
                },
                signer: String::new(),
                key: String::new(),
                fingerprint: String::new(),
                primary_fingerprint: String::new(),
                trust: "undefined",
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn template(
    destination: &mut impl Write,
    mut text: &[u8],
    entry: &HistoryEntry,
    (commit, subject): (&Commit<'_>, &[u8]),
    format: &Format<'_>,
    verifier: &mut Option<Verifier<'_>>,
    selector: Option<&Selector<'_>>,
    graph_width: usize,
) -> Result<()> {
    let mut automatic = false;
    let mut column = graph_width;
    let mut sig_cache: Option<SignatureInfo> = None;
    let advance = |column: &mut usize, text: &[u8]| {
        if let Some(last) = text.iter().rposition(|&byte| byte == b'\n') {
            *column = graph_width + columns_of_field(&text[last + 1..]);
        } else {
            *column += columns_of_field(text);
        }
    };
    let mut padded = Vec::new();
    let mut field = Vec::new();
    let mut padding = None;
    while let Some(position) = text.iter().position(|&byte| byte == b'%') {
        destination.write_all(&text[..position])?;
        advance(&mut column, &text[..position]);
        let token = &text[position + 1..];
        if let Some((directive, len)) = Padding::parse(token) {
            padding = Some(directive);
            if len == 0 {
                destination.write_all(b"%")?;
                column += 1;
            }
            text = &token[len..];
            continue;
        }
        let out = &mut field;
        let length = match token {
            [b'(', ..] if let Some((options, len)) = describe_atom(token) => {
                let mut state = format.descriptions.borrow_mut();
                let cache = match &mut *state {
                    Some(cache) => cache,
                    None => state.insert(Box::new(rgit_core::describe::PrettyDescribe::new(
                        format.repo,
                    )?)),
                };
                out.write_all(&cache.pretty(entry.id, &options)?)?;
                len
            }
            [
                b'G',
                field @ (b'?' | b'G' | b'S' | b'K' | b'F' | b'P' | b'T'),
                ..,
            ] => {
                let info = match &sig_cache {
                    Some(info) => info,
                    None => sig_cache.insert(evaluate_signature(entry, format, verifier)?),
                };
                match field {
                    b'?' => out.write_all(&[info.code])?,
                    b'G' => out.write_all(&info.raw)?,
                    b'S' => out.write_all(info.signer.as_bytes())?,
                    b'K' => out.write_all(info.key.as_bytes())?,
                    b'F' => out.write_all(info.fingerprint.as_bytes())?,
                    b'P' => out.write_all(info.primary_fingerprint.as_bytes())?,
                    b'T' => out.write_all(info.trust.as_bytes())?,
                    _ => unreachable!(),
                }
                2
            }
            [b'g', field @ (b'd' | b'D' | b's' | b'n' | b'e'), ..] => {
                if let Some(selector) = selector {
                    out.write_all(match field {
                        b'd' => &selector.short,
                        b'D' => &selector.full,
                        b'n' => selector.person.name,
                        b'e' => selector.person.email,
                        _ => selector.message,
                    })?;
                }
                2
            }
            [b'N', ..] if format.notes.is_some() => {
                if let Some(notes) = &format.notes {
                    notes.write(out, entry.id, false)?;
                }
                1
            }
            [token @ (b'H' | b'h'), ..] => {
                if automatic {
                    out.write_all(b"\x1b[33m")?;
                }
                if *token == b'H' {
                    write!(out, "{}", entry.id)?;
                } else {
                    out.write_all(entry.abbreviation.as_bytes())?;
                }
                if automatic {
                    out.write_all(b"\x1b[m")?;
                }
                1
            }
            [b'T', ..] => {
                write!(out, "{}", commit.tree)?;
                1
            }
            [b't', ..] => {
                write!(out, "{}", format.short(commit.tree)?)?;
                1
            }
            [token @ (b'P' | b'p'), ..] => {
                for (index, &parent) in entry.display_parents.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b" ")?;
                    }
                    if *token == b'p' {
                        write!(out, "{}", format.short(parent)?)?;
                    } else {
                        write!(out, "{parent}")?;
                    }
                }
                1
            }
            [token @ (b'd' | b'D'), ..] => {
                if automatic {
                    decorate_colored(out, entry, *token == b'd', &format.decoration_colors)?;
                } else {
                    decorate(out, entry, *token == b'd')?;
                }
                1
            }
            [b'm', ..] => {
                out.write_all(&[entry.mark.unwrap_or(b'>')])?;
                1
            }
            [b'S', ..] => {
                out.write_all(&entry.source)?;
                1
            }
            [b'e', ..] => {
                out.write_all(commit.encoding.unwrap_or_default())?;
                1
            }
            [b's', ..] => {
                out.write_all(subject)?;
                1
            }
            [b'f', ..] => {
                // Only the first line, even when the subject wraps.
                let line = subject_lines(commit.message).next();
                out.write_all(&sanitized_subject(line.unwrap_or_default()))?;
                1
            }
            [b'b', ..] => {
                out.write_all(body(commit.message))?;
                1
            }
            [b'(', ..]
                if let Some(config) = &format.trailers
                    && let Some((len, options)) = crate::log_trailers::parse(token) =>
            {
                out.write_all(&crate::log_trailers::render(
                    commit.message,
                    config,
                    &options,
                ))?;
                len
            }
            [b'B', ..] => {
                out.write_all(commit.message)?;
                1
            }
            [
                identity @ (b'a' | b'c'),
                field @ (b'n' | b'e' | b'N' | b'E' | b'l' | b'L' | b't' | b'd' | b'i' | b'I' | b'D'
                | b'r' | b's'),
                ..,
            ] => {
                let person = if *identity == b'a' {
                    &commit.author
                } else {
                    &commit.committer
                };
                match field {
                    b'l' | b'L' => {
                        let email = if *field == b'L' {
                            format.canonical().map_person(person).email
                        } else {
                            person.email
                        };
                        out.write_all(email.split(|b| *b == b'@').next().unwrap_or_default())?;
                    }
                    b'n' => out.write_all(person.name)?,
                    b'e' => out.write_all(person.email)?,
                    b'N' => out.write_all(format.canonical().map_person(person).name)?,
                    b'E' => out.write_all(format.canonical().map_person(person).email)?,
                    // With no parseable zone Git leaves the short and strict
                    // ISO placeholders literal and expands other dates to empty.
                    mode if person.display_zone().is_none() => {
                        if matches!(mode, b'I' | b's') {
                            out.write_all(&[b'%', *identity, *mode])?;
                        }
                    }
                    mode => {
                        let date = match mode {
                            b't' => Date::Unix,
                            b'i' => Date::Iso,
                            b'I' => Date::Strict,
                            b'D' => Date::Rfc,
                            b'r' => Date::Relative,
                            b's' => Date::Short,
                            _ => format.date,
                        };
                        out.write_all(date.render(person).as_bytes())?;
                    }
                }
                2
            }
            [b'C', rest @ ..] => {
                if let Some(spec) = rest.strip_prefix(b"(")
                    && let Some(end) = spec.iter().position(|&byte| byte == b')')
                {
                    automatic = &spec[..end] == b"auto" && format.color_enabled(b"auto");
                    color(out, &spec[..end], format)?;
                    end + 3
                } else if let Some(name) = [b"red".as_slice(), b"green", b"blue", b"reset"]
                    .into_iter()
                    .find(|name| rest.starts_with(name))
                {
                    automatic = false;
                    color(out, name, format)?;
                    name.len() + 1
                } else {
                    out.write_all(b"%")?;
                    0
                }
            }
            [b'x', high, low, ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                let nibble = |byte: u8| {
                    if byte.is_ascii_digit() {
                        byte - b'0'
                    } else {
                        byte.to_ascii_lowercase() - b'a' + 10
                    }
                };
                out.write_all(&[nibble(*high) * 16 + nibble(*low)])?;
                3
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
        // Keep adjacent color escapes with the padded field. Left padding
        // must precede the escape that enables a background color.
        if padding.is_some()
            && token.first() == Some(&b'C')
            && length > 0
            && token[length..].starts_with(b"%")
        {
            text = &token[length..];
            continue;
        }
        if !matches!(token.first(), Some(b'C' | b'%'))
            && let Some(width) = padding.take()
        {
            padded.clear();
            width.append(&mut padded, &field, column);
            std::mem::swap(&mut field, &mut padded);
        }
        destination.write_all(&field)?;
        advance(&mut column, &field);
        field.clear();
        text = &token[length..];
    }
    destination.write_all(text)?;
    Ok(())
}

fn body(mut message: &[u8]) -> &[u8] {
    let mut in_subject = false;
    while !message.is_empty() {
        let end = message
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(message.len());
        let blank = trim_line(&message[..end]).is_empty();
        if blank && in_subject {
            break;
        }
        in_subject |= !blank;
        message = message.get(end + 1..).unwrap_or_default();
    }
    while let Some(end) = message.iter().position(|&byte| byte == b'\n') {
        if !trim_line(&message[..end]).is_empty() {
            break;
        }
        message = &message[end + 1..];
    }
    message
}

fn sanitized_subject(subject: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut separator = false;
    for &byte in subject {
        if byte.is_ascii_alphanumeric() || b"._".contains(&byte) {
            if separator && !result.is_empty() && !result.ends_with(b"-") {
                result.push(b'-');
            }
            if byte != b'.' || !result.ends_with(b".") {
                result.push(byte);
            }
            separator = false;
        } else {
            separator = true;
        }
    }
    while result.last() == Some(&b'.') {
        result.pop();
    }
    if result.last() == Some(&b'-') {
        result.pop();
    }
    result
}

fn color(out: &mut impl Write, specification: &[u8], format: &Format<'_>) -> Result<()> {
    if specification == b"auto" {
        return Ok(());
    }
    let (mode, specification) = specification
        .iter()
        .position(|&byte| byte == b',')
        .map_or((&[][..], specification), |comma| {
            (&specification[..comma], &specification[comma + 1..])
        });
    if !format.color_enabled(mode) {
        return Ok(());
    }
    let colors = [
        b"black".as_slice(),
        b"red",
        b"green",
        b"yellow",
        b"blue",
        b"magenta",
        b"cyan",
        b"white",
    ];
    let mut codes = Vec::new();
    let mut background = false;
    for word in specification
        .split(|&byte| byte == b' ')
        .filter(|word| !word.is_empty())
    {
        let code = match word {
            b"reset" => 0,
            b"bold" => 1,
            b"dim" => 2,
            b"italic" => 3,
            b"ul" => 4,
            b"blink" => 5,
            b"reverse" => 7,
            b"strike" => 9,
            b"normal" => continue,
            _ => {
                let (name, base) = word
                    .strip_prefix(b"bright")
                    .map_or((word, 30), |name| (name, 90));
                let Some(index) = colors.iter().position(|&color| color == name) else {
                    return Err("unsupported pretty color".into());
                };
                let code = base + index + 10 * usize::from(background);
                background = true;
                code
            }
        };
        codes.push(code.to_string());
    }
    if codes == ["0"] {
        out.write_all(b"\x1b[m")?;
    } else if !codes.is_empty() {
        write!(out, "\x1b[{}m", codes.join(";"))?;
    }
    Ok(())
}

pub(crate) fn date(person: &Person<'_>, iso: bool) -> String {
    if iso { Date::Iso } else { Date::Default }.render(person)
}

fn append_diff(
    out: &mut Vec<u8>,
    entry: &HistoryEntry,
    format: &Format<'_>,
    stats: StatFormat,
) -> Result<()> {
    let changes = &entry.diff;
    let mut directories = Vec::new();
    let mut rows = changes.stats.as_slice();
    if let Some(spec) = &format.dirstat {
        spec.mode.write_parts(
            &mut directories,
            changes.damage.as_deref().unwrap_or_default(),
            rows.iter().map(|stat| (stat.path.as_slice(), stat)),
        )?;
        if !spec.show_stat {
            rows = &[];
        }
    }
    if changes.combined.is_none()
        && changes.damage.is_none()
        && changes.patch.is_empty()
        && changes.stats.is_empty()
        && entry.files.is_empty()
    {
        return Ok(());
    }
    if matches!(format.layout, Layout::Oneline) && changes.combined.is_some() {
        out.write_all(b"\n")?;
    }
    if !out.is_empty() && !matches!(format.layout, Layout::Oneline) {
        if matches!(stats, StatFormat::Full)
            && !rows.is_empty()
            && !changes.patch.is_empty()
            && changes.combined.is_none()
        {
            out.write_all(b"---\n")?;
        } else {
            out.write_all(b"\n")?;
        }
        if rows.is_empty() && !out[..out.len() - 1].ends_with(b"\n") && !changes.patch.is_empty() {
            out.write_all(b"\n")?;
        }
    }
    if let Some(combined) = &changes.combined {
        for (path, statuses) in combined {
            if entry.name_status {
                out.write_all(statuses)?;
                out.write_all(b"\t")?;
            }
            write_entry_path(out, path, false, false)?;
        }
    }
    for change in &entry.files {
        if entry.name_status {
            out.write_all(&[change.status])?;
            if let Some(before) = &change.before {
                write!(out, "{:03}\t", change.score)?;
                write_quoted_path(out, before, false, false)?;
            } else if change.score != 0 {
                write!(out, "{:03}", change.score)?;
            }
            out.write_all(b"\t")?;
        }
        write_entry_path(out, &change.path, false, false)?;
    }
    match stats {
        StatFormat::Full => stat_rows(out, rows, format.patch_color, StatLimits::default())?,
        StatFormat::Short => shortstat(out, rows)?,
        StatFormat::Numstat => {
            for row in rows {
                numstat_counts(out, row)?;
                stat_path(out, row.from.as_deref(), &row.path)?;
                out.write_all(b"\n")?;
            }
        }
    }
    out.extend_from_slice(&directories);
    if !changes.patch.is_empty() {
        if !changes.stats.is_empty() {
            out.push(b'\n');
        }
        write_history_patch(out, &changes.patch, format)?;
    }
    Ok(())
}

pub(crate) fn write_history_patch(
    out: &mut Vec<u8>,
    patch: &[u8],
    format: &Format<'_>,
) -> Result<()> {
    if !format.patch_color {
        out.extend_from_slice(patch);
    } else {
        crate::diff_cli::history_patch(out, patch, format.moved)?;
    }
    Ok(())
}

pub(crate) fn stat_path(out: &mut impl Write, from: Option<&[u8]>, path: &[u8]) -> Result<()> {
    let Some(from) = from else {
        write_quoted_path(out, path, false, false)?;
        return Ok(());
    };
    // Quote each endpoint before deciding whether a shared directory can
    // be collapsed. Quoted names must be printed in full on both sides.
    let mut old = Vec::new();
    let mut new = Vec::new();
    write_quoted_path(&mut old, from, false, false)?;
    write_quoted_path(&mut new, path, false, false)?;
    if old != from || new != path {
        out.write_all(&old)?;
        out.write_all(b" => ")?;
        out.write_all(&new)?;
    } else {
        out.write_all(&rgit_core::rename_stat_path(from, path))?;
    }
    Ok(())
}

pub(crate) fn numstat_counts(out: &mut impl Write, row: &FileStat) -> Result<()> {
    if row.binary_sizes.is_some() {
        out.write_all(b"-\t-\t")?;
    } else {
        write!(out, "{}\t{}\t", row.insertions, row.deletions)?;
    }
    Ok(())
}
pub fn objects(
    out: &mut impl Write,
    objects: &[ShowObject],
    format: &Format<'_>,
    stats: StatFormat,
    verifier: &mut Option<Verifier<'_>>,
) -> Result<()> {
    for (i, object) in objects.iter().enumerate() {
        match object {
            ShowObject::Commit(entry) => {
                history(
                    out,
                    std::slice::from_ref(entry.as_ref()),
                    format,
                    false,
                    stats,
                    verifier,
                )?;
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
                signing_cli::show(out, verifier, ObjectKind::Tag, data)?;
                if let Some(tagger) = tagger {
                    person(out, b"Tagger: ", &tagger)?;
                    if format.separates() {
                        writeln!(out, "Date:   {}", format.date.render(&tagger))?;
                    }
                }
                if !message.is_empty() {
                    out.write_all(b"\n")?;
                    out.write_all(message)?;
                    if format.separates() && !message.ends_with(b"\n") {
                        out.write_all(b"\n")?;
                    }
                }
                if i + 1 < objects.len() && format.separates() {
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

struct DecorationColors {
    head: Vec<u8>,
    branch: Vec<u8>,
    remote: Vec<u8>,
    tag: Vec<u8>,
    stash: Vec<u8>,
}

fn finish_header(out: &mut impl Write, entry: &HistoryEntry, format: &Format<'_>) -> Result<()> {
    let related = if format.show_parents {
        &entry.display_parents
    } else {
        format
            .children
            .get(&entry.id)
            .map_or(&[][..], Vec::as_slice)
    };
    for &id in related {
        if format.abbreviate_header {
            write!(out, " {}", format.short(id)?)?;
        } else {
            write!(out, " {id}")?;
        }
    }
    if let Some(parent) = entry.diff.from_parent {
        if format.abbreviate_header {
            write!(out, " (from {})", format.short(parent)?)?;
        } else {
            write!(out, " (from {parent})")?;
        }
    }
    if format.color_enabled {
        out.write_all(b"\x1b[m")?;
        decorate_colored(out, entry, true, &format.decoration_colors)
    } else {
        decorate(out, entry, true)
    }
}

fn decorate_colored(
    out: &mut impl Write,
    entry: &HistoryEntry,
    wrapped: bool,
    colors: &DecorationColors,
) -> Result<()> {
    if entry.decorations.is_empty() {
        return Ok(());
    }
    if wrapped {
        out.write_all(b"\x1b[33m (\x1b[m")?;
    }
    for (index, decoration) in entry.decorations.iter().enumerate() {
        if index != 0 {
            out.write_all(b"\x1b[33m, \x1b[m")?;
        }
        let style = match decoration.kind {
            DecorationKind::Head => &colors.head,
            DecorationKind::Branch => &colors.branch,
            DecorationKind::Tag => &colors.tag,
            DecorationKind::Remote => &colors.remote,
            DecorationKind::Stash => &colors.stash,
        };
        let name = &decoration.label;
        if let Some(branch) = name.strip_prefix(b"HEAD -> ") {
            terminal::paint(out, Some(style), b"HEAD")?;
            out.write_all(b"\x1b[33m -> \x1b[m")?;
            terminal::paint(out, Some(&colors.branch), branch)?;
        } else if let Some(tag) = name.strip_prefix(b"tag: ") {
            terminal::paint(out, Some(style), b"tag: ")?;
            terminal::paint(out, Some(style), tag)?;
        } else {
            terminal::paint(out, Some(style), name)?;
        }
    }
    if wrapped {
        out.write_all(b"\x1b[33m)\x1b[m")?;
    }
    Ok(())
}

fn decorate(out: &mut impl Write, entry: &HistoryEntry, wrapped: bool) -> Result<()> {
    if !entry.decorations.is_empty() {
        if wrapped {
            out.write_all(b" (")?;
        }
        for (i, name) in entry.decorations.iter().enumerate() {
            if i != 0 {
                out.write_all(b", ")?;
            }
            out.write_all(&name.label)?;
        }
        if wrapped {
            out.write_all(b")")?;
        }
    }
    Ok(())
}

pub fn diff(out: &mut impl Write, changes: &CommitDiff) -> Result<()> {
    diff_colored(out, changes, false)
}

pub(crate) fn diff_colored(out: &mut impl Write, changes: &CommitDiff, color: bool) -> Result<()> {
    diff_stat(out, changes, color, StatLimits::default())
}

#[derive(Default)]
pub(crate) struct StatLimits {
    pub width: Option<usize>,
    pub name: Option<usize>,
    pub graph: Option<usize>,
    pub count: Option<usize>,
}

pub(crate) fn diff_stat(
    out: &mut impl Write,
    changes: &CommitDiff,
    color: bool,
    limits: StatLimits,
) -> Result<()> {
    if color {
        terminal::patch(out, &changes.patch)?;
    } else {
        out.write_all(&changes.patch)?;
    }
    stat_rows(out, &changes.stats, color, limits)
}

fn stat_rows(
    out: &mut impl Write,
    stats: &[FileStat],
    color: bool,
    limits: StatLimits,
) -> Result<()> {
    if stats.is_empty() {
        return Ok(());
    }
    let mut paths = Vec::new();
    let count = limits.count.filter(|&c| c != 0).unwrap_or(usize::MAX);
    for stat in stats.iter().take(count) {
        let mut path = Vec::new();
        stat_path(&mut path, stat.from.as_deref(), &stat.path)?;
        paths.push(path);
    }
    let name_width = paths.iter().map(Vec::len).max().unwrap_or_default();
    let num_width = stats
        .iter()
        .take(count)
        .map(|stat| {
            if stat.binary_sizes.is_some() {
                3
            } else {
                (stat.insertions + stat.deletions).to_string().len()
            }
        })
        .max()
        .unwrap_or(1);
    let width = limits
        .width
        .filter(|&n| n > 0)
        .unwrap_or(80)
        .max(num_width + 22);
    let available = width - num_width - 6;
    let largest = stats
        .iter()
        .take(count)
        .map(|s| s.insertions + s.deletions)
        .max()
        .unwrap_or(0);
    let graph_limit = limits.graph.filter(|&n| n > 0).unwrap_or(usize::MAX);
    // Give the graph the space left by short names. For long names
    // reserve roughly three eighths of the line for the numeric column
    // and bars, with at least six columns when scaling is necessary.
    let requested = name_width.min(limits.name.filter(|&n| n > 0).unwrap_or(usize::MAX));
    let preferred = width - width.saturating_mul(3) / 8;
    let graph = largest.min(graph_limit);
    let name_width = if graph <= available.saturating_sub(requested.min(preferred)) {
        requested.min(available - graph.min(available))
    } else {
        requested.min(preferred).min(available - 6)
    };
    let cap = (available - name_width).max(1).min(graph_limit);
    let scale = |lines: usize| {
        if largest <= cap || lines == 0 {
            lines
        } else {
            1 + lines.saturating_mul(cap - 1) / largest
        }
    };
    for (path, stat) in paths.iter().zip(stats) {
        out.write_all(b" ")?;
        let used = if path.len() > name_width {
            out.write_all(b"...")?;
            let tail = &path[path.len() - name_width.saturating_sub(3)..];
            let suffix = tail
                .iter()
                .position(|&b| b == b'/')
                .map_or(tail, |i| &tail[i..]);
            out.write_all(suffix)?;
            3 + suffix.len()
        } else {
            out.write_all(path)?;
            path.len()
        };
        write!(
            out,
            "{:width$} |",
            "",
            width = name_width.saturating_sub(used)
        )?;
        if stat.unchanged_binary {
            writeln!(out, " {:>num_width$}", "Bin")?;
        } else if let Some((old, new)) = stat.binary_sizes {
            write!(out, " {:>num_width$} ", "Bin")?;
            terminal::paint(
                out,
                color.then_some(b"\x1b[31m"),
                old.to_string().as_bytes(),
            )?;
            out.write_all(b" -> ")?;
            terminal::paint(
                out,
                color.then_some(b"\x1b[32m"),
                new.to_string().as_bytes(),
            )?;
            out.write_all(b" bytes\n")?;
        } else {
            let count = stat.insertions + stat.deletions;
            write!(out, " {count:>num_width$}")?;
            if count != 0 {
                // Round the smaller side first and preserve both signs.
                let bars = scale(count);
                let smaller = scale(stat.insertions.min(stat.deletions));
                let larger = bars.saturating_sub(smaller).max(1);
                let (plus, minus) = if stat.insertions >= stat.deletions {
                    (larger, smaller)
                } else {
                    (smaller, larger)
                };
                out.write_all(b" ")?;
                let runs: [(&str, usize, &[u8]); 2] =
                    [("+", plus, b"\x1b[32m"), ("-", minus, b"\x1b[31m")];
                for (sign, run, style) in runs {
                    if run != 0 {
                        terminal::paint(out, color.then_some(style), sign.repeat(run).as_bytes())?;
                    }
                }
            }
            out.write_all(b"\n")?;
        }
    }
    if stats.len() > count {
        writeln!(out, " ...")?;
    }
    shortstat(out, stats)
}

pub(crate) fn shortstat(out: &mut impl Write, stats: &[FileStat]) -> Result<()> {
    if stats.is_empty() {
        return Ok(());
    }
    let total = |key: fn(&FileStat) -> usize| stats.iter().map(key).sum::<usize>();
    let (files, added, deleted) = (
        stats.len(),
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
