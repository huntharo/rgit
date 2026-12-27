//! Repository-local configuration edits preserve untouched source bytes.

use std::ops::Range;

use rgit_kernel::config::{key_first_byte, key_name_byte};

use crate::{
    Error,
    store::{
        config::{Config, Entry},
        config_query::Pattern,
    },
};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError, boxed, read},
    failpoint,
};

const CONFIG: &[u8] = b"config";
const LIMIT: usize = 8 * 1024 * 1024;

pub(super) type Edit = (Range<usize>, Vec<u8>);

impl LocalRepository {
    pub fn local_config(&self) -> Result<Config, Error> {
        Config::parse(read(&self.common, CONFIG, LIMIT)?.unwrap_or_default()).map_err(boxed)
    }

    pub fn config_get(&self, key: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let (section, subsection, name) = split_key(key)?;
        Ok(self
            .local_config()?
            .entries()
            .iter()
            .filter(|entry| matches(entry, section, subsection, name))
            .map(|entry| entry.value.clone().unwrap_or_default())
            .collect())
    }

    pub fn config_set(&self, key: &[u8], value: &[u8]) -> Result<bool, Error> {
        self.config_change_matching(key, Some(value), false, None)
    }

    pub fn config_change_matching(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        all: bool,
        pattern: Option<&Pattern>,
    ) -> Result<bool, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        change_config_at(&self.common, CONFIG, key, value, all, pattern)
    }

    pub fn config_unset(&self, key: &[u8], all: bool) -> Result<bool, Error> {
        self.config_unset_matching(key, all, None)
    }

    pub fn config_unset_matching(
        &self,
        key: &[u8],
        all: bool,
        pattern: Option<&Pattern>,
    ) -> Result<bool, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        change_config_at(&self.common, CONFIG, key, None, all, pattern)
    }
}

fn append_value(config: &Config, key: &[u8], value: &[u8]) -> Result<Vec<Edit>, Error> {
    let (section, subsection, name) = split_key(key)?;
    let mut bytes = header(section, subsection)?;
    bytes.extend_from_slice(b"\n\t");
    bytes.extend(assignment(name, value)?);
    bytes.push(b'\n');
    Ok(vec![append(config, bytes)])
}

/// Select values on the parsed (unquoted, continued) value bytes.
pub enum ConfigMatch<'a> {
    All,
    Pattern(&'a Pattern),
    Fixed(&'a [u8]),
}

/// Plan one atomic edit against the preimage held by the config writer.
pub enum ConfigEdit<'a> {
    Append(&'a [u8], &'a [u8]),
    ReplaceAll(&'a [u8], &'a [u8], ConfigMatch<'a>),
    RenameSection(&'a [u8], &'a [u8]),
}

impl ConfigEdit<'_> {
    fn plan(&self, config: &Config) -> Result<Vec<Edit>, Error> {
        match self {
            Self::Append(key, value) => append_value(config, key, value),
            Self::ReplaceAll(key, value, filter) => replace_all(config, key, value, filter),
            Self::RenameSection(old, new) => rename_section(config, old, new),
        }
    }

    pub fn apply_file(&self, path: &std::path::Path) -> Result<bool, Error> {
        let parent = path
            .parent()
            .ok_or(WorkflowError::Malformed("config parent"))?;
        let name = path
            .file_name()
            .ok_or(WorkflowError::Malformed("config file name"))?;
        let root = crate::fsx::Anchor::open(parent, crate::fsx::Root::ExplicitDiff)?;
        edit_named(
            &root,
            name.as_encoded_bytes(),
            |config| Ok((self.plan(config)?, ())),
            |()| Ok(()),
        )
    }

    pub fn valid_section(name: &[u8]) -> bool {
        let (section, sub) = section_parts(name);
        valid_name(section) && sub.is_none_or(|value| !value.iter().any(|b| b"\r\n\0".contains(b)))
    }
}

fn section_parts(name: &[u8]) -> (&[u8], Option<&[u8]>) {
    split_once(name, b'.').map_or((name, None), |(s, t)| (s, Some(t)))
}

/// Keep other physical lines intact, including comments between variables.
fn line_end(raw: &[u8], at: usize) -> usize {
    raw[at..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(raw.len(), |i| at + i + 1)
}

fn indent_start(raw: &[u8], mut at: usize) -> usize {
    while at > 0 && matches!(raw[at - 1], b' ' | b'\t') {
        at -= 1;
    }
    at
}

fn replace_all(
    config: &Config,
    key: &[u8],
    value: &[u8],
    filter: &ConfigMatch<'_>,
) -> Result<Vec<Edit>, Error> {
    let (section, sub, name) = split_key(key)?;
    let raw = config.raw();
    let mut edits = Vec::new();
    for (entry, span) in config.entries().iter().zip(&config.variables) {
        if !matches(entry, section, sub, name) {
            continue;
        }
        let selected = match filter {
            ConfigMatch::All => true,
            ConfigMatch::Pattern(pattern) => pattern.matches_value(entry.value.as_deref())?,
            // A bare key always participates in a literal replacement.
            ConfigMatch::Fixed(text) => entry.value.as_deref().is_none_or(|v| v == *text),
        };
        if selected {
            let start = indent_start(raw, span.start);
            edits.push((start..line_end(raw, span.end), Vec::new()));
        }
    }
    let quoted = quote(value, true)?;
    let formatted = if value.starts_with(b" ")
        || value.ends_with(b" ")
        || value.iter().any(|b| matches!(b, b'#' | b';'))
    {
        &quoted[..]
    } else {
        &quoted[1..quoted.len() - 1]
    };
    let mut line = [b"\t".as_slice(), name, b" = ", formatted, b"\n"].concat();
    // Git collapses matches at the position of the last one. An assignment
    // sharing a line with its header must leave the header terminated.
    for (range, replacement) in &mut edits {
        if range.start > 0 && raw[range.start - 1] != b'\n' {
            replacement.push(b'\n');
        }
    }
    if let Some((_, replacement)) = edits.last_mut() {
        replacement.append(&mut line);
    } else if let Some((_, header)) = config
        .headers
        .iter()
        .rev()
        .find(|((s, t), _)| s.eq_ignore_ascii_case(section) && t.as_deref() == sub)
    {
        let end = config.variables.partition_point(|v| v.start < header.end);
        let next = config
            .headers
            .partition_point(|(_, r)| r.start < header.end);
        let bound = config.headers.get(next).map_or(raw.len(), |(_, r)| r.start);
        let last = config.variables[end..]
            .iter()
            .take_while(|v| v.start < bound)
            .last();
        // In an empty section Git inserts immediately after the header
        // (and its line ending), before any inline whitespace or comment.
        let pos = if let Some(variable) = last {
            line_end(raw, variable.end)
        } else {
            header.end
                + match &raw[header.end..] {
                    [b'\r', b'\n', ..] => 2,
                    [b'\n', ..] => 1,
                    _ => 0,
                }
        };
        if !raw[..pos].ends_with(b"\n") {
            line.insert(0, b'\n');
        }
        edits.push((pos..pos, line));
    } else {
        edits.push(append(
            config,
            [header(section, sub)?, vec![b'\n'], line].concat(),
        ));
    }
    Ok(edits)
}

fn rename_section(config: &Config, old: &[u8], new: &[u8]) -> Result<Vec<Edit>, Error> {
    if !ConfigEdit::valid_section(new) {
        return Err(WorkflowError::Malformed("section name").into());
    }
    let (section, sub) = section_parts(new);
    let mut replacement = header(section, sub)?;
    replacement.push(b'\n');
    let raw = config.raw();
    let (old_section, old_sub) = section_parts(old);
    let mut consumed = 0;
    let mut remaining = LIMIT;
    let mut edits = Vec::new();
    for ((_, sub), span) in &config.headers {
        // Unlike key lookup, rename-section matches the original spelling.
        let spelling = &raw[span.start + 1..span.end - 1];
        let matched = if spelling.contains(&b'"') {
            spelling.split(|b| b.is_ascii_whitespace()).next() == Some(old_section)
                && sub.as_deref() == old_sub
        } else {
            spelling == old
        };
        if !matched {
            continue;
        }
        let mut end = span.end;
        while matches!(raw.get(end), Some(b' ' | b'\t' | b'\r')) {
            end += 1;
        }
        let inline = end < raw.len() && raw[end] != b'\n';
        if raw.get(end) == Some(&b'\n') {
            end += 1;
        }
        let start = indent_start(raw, span.start);
        // Adjacent inline headers can share whitespace. The previous
        // replacement already consumes it.
        let start = if start > 0 && raw[start - 1] == b']' {
            span.start
        } else {
            start
        };
        // Charge the immutable output prefix before allocating the next
        // copy. A later header can still shrink the unprocessed suffix.
        remaining = remaining
            .checked_sub(start - consumed)
            .and_then(|n| n.checked_sub(replacement.len()))
            .and_then(|n| n.checked_sub(usize::from(inline)))
            .ok_or(WorkflowError::Limit("repository config"))?;
        consumed = end;
        let mut bytes = replacement.clone();
        if inline {
            bytes.push(b'\t');
        }
        edits.push((start..end, bytes));
    }
    if raw.len() - consumed > remaining {
        return Err(WorkflowError::Limit("repository config").into());
    }
    Ok(edits)
}

pub fn config_file_append(path: &std::path::Path, key: &[u8], value: &[u8]) -> Result<bool, Error> {
    ConfigEdit::Append(key, value).apply_file(path)
}

fn change_config_at(
    root: &crate::fsx::Anchor,
    file: &[u8],
    key: &[u8],
    value: Option<&[u8]>,
    all: bool,
    pattern: Option<&Pattern>,
) -> Result<bool, Error> {
    let (section, subsection, name) = split_key(key)?;
    edit_named(
        root,
        file,
        |config| {
            let mut edits = Vec::new();
            let replacement = value
                .map(|value| assignment(name, value))
                .transpose()?
                .unwrap_or_default();
            for (entry, range) in config.entries().iter().zip(&config.variables) {
                if matches(entry, section, subsection, name)
                    && pattern.map_or(Ok(true), |p| p.matches_value(entry.value.as_deref()))?
                {
                    // A replacement collapses all matching entries to one.
                    edits.push((
                        range.clone(),
                        if edits.is_empty() {
                            replacement.clone()
                        } else {
                            Vec::new()
                        },
                    ));
                }
            }
            if edits.len() > 1 && !all {
                return Err(Error::MultipleConfigValues(key.to_vec()));
            }
            if edits.is_empty()
                && let Some(value) = value
            {
                edits = append_value(config, key, value)?;
            }
            Ok((edits, ()))
        },
        |()| Ok(()),
    )
}

impl LocalRepository {
    pub(super) fn edit_config(
        &self,
        plan: impl FnOnce(&Config) -> Result<Vec<Edit>, Error>,
    ) -> Result<bool, Error> {
        self.edit_config_with(|config| Ok((plan(config)?, ())), |()| Ok(()))
    }

    pub(super) fn edit_config_with<T>(
        &self,
        plan: impl FnOnce(&Config) -> Result<(Vec<Edit>, T), Error>,
        prerequisite: impl FnOnce(T) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        edit_at(&self.common, plan, prerequisite)
    }
}

pub(super) fn edit_at<T>(
    root: &crate::fsx::Anchor,
    plan: impl FnOnce(&Config) -> Result<(Vec<Edit>, T), Error>,
    prerequisite: impl FnOnce(T) -> Result<(), Error>,
) -> Result<bool, Error> {
    edit_named(root, CONFIG, plan, prerequisite)
}

impl crate::Repository {
    pub fn config_append(&self, key: &[u8], value: &[u8], worktree: bool) -> Result<bool, Error> {
        self.apply_config_edit(&ConfigEdit::Append(key, value), worktree)
    }

    fn require_single_worktree(&self) -> Result<(), Error> {
        let common = self.inner.shared();
        if self.git_dir() != self.common_dir()
            || common.lstat(b"worktrees")?.is_some() && !common.read_dir(b"worktrees")?.is_empty()
        {
            return Err(WorkflowError::Malformed("worktree config extension is disabled").into());
        }
        Ok(())
    }

    pub fn apply_config_edit(&self, edit: &ConfigEdit<'_>, worktree: bool) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let plan = |config: &Config| Ok((edit.plan(config)?, ()));
        if worktree && self.inner.format().worktree_config {
            edit_named(self.inner.git_anchor(), b"config.worktree", plan, |()| {
                Ok(())
            })
        } else if worktree {
            self.require_single_worktree()?;
            edit_at(self.inner.shared(), plan, |()| {
                self.require_single_worktree()
            })
        } else {
            edit_at(self.inner.shared(), plan, |()| Ok(()))
        }
    }

    pub fn worktree_config_change(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        all: bool,
    ) -> Result<bool, Error> {
        self.worktree_config_change_matching(key, value, all, None)
    }

    pub fn worktree_config_change_matching(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        all: bool,
        pattern: Option<&Pattern>,
    ) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if self.inner.format().worktree_config {
            change_config_at(
                self.inner.git_anchor(),
                b"config.worktree",
                key,
                value,
                all,
                pattern,
            )
        } else {
            self.require_single_worktree()?;
            change_config_at(self.inner.shared(), CONFIG, key, value, all, pattern)
        }
    }
}

/// Edit the operator-selected system or global config with the same lock and
/// compare-and-swap protocol used for repository config.
pub fn config_file_change(
    path: &std::path::Path,
    key: &[u8],
    value: Option<&[u8]>,
    all: bool,
) -> Result<bool, Error> {
    config_file_change_matching(path, key, value, all, None)
}

fn section_edits(config: &Config, name: &[u8]) -> Result<Vec<Edit>, Error> {
    let (section, sub) = section_parts(name);
    if !valid_name(section) {
        return Err(WorkflowError::Malformed("section name").into());
    }
    let matches = |s: &[u8], t: Option<&[u8]>| s.eq_ignore_ascii_case(section) && t == sub;
    let mut edits = Vec::new();
    for ((s, t), span) in &config.headers {
        if matches(s, t.as_deref()) {
            edits.push((span.clone(), Vec::new()));
        }
    }
    for (entry, span) in config.entries().iter().zip(&config.variables) {
        if matches(&entry.section, entry.subsection.as_deref()) {
            edits.push((span.clone(), Vec::new()));
        }
    }
    Ok(edits)
}
impl LocalRepository {
    pub fn remove_config_section(&self, name: &[u8]) -> Result<bool, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.edit_config(|config| section_edits(config, name))
    }
}
pub fn config_file_remove_section(path: &std::path::Path, section: &[u8]) -> Result<bool, Error> {
    let root = crate::fsx::Anchor::open(
        path.parent()
            .ok_or(WorkflowError::Malformed("config parent"))?,
        crate::fsx::Root::ExplicitDiff,
    )?;
    let file = path
        .file_name()
        .ok_or(WorkflowError::Malformed("config file name"))?;
    edit_named(
        &root,
        file.as_encoded_bytes(),
        |config| Ok((section_edits(config, section)?, ())),
        |()| Ok(()),
    )
}

pub fn config_file_change_matching(
    path: &std::path::Path,
    key: &[u8],
    value: Option<&[u8]>,
    all: bool,
    pattern: Option<&Pattern>,
) -> Result<bool, Error> {
    let parent = path
        .parent()
        .ok_or(WorkflowError::Malformed("config parent"))?;
    let name = path
        .file_name()
        .ok_or(WorkflowError::Malformed("config file name"))?;
    let root = crate::fsx::Anchor::open(parent, crate::fsx::Root::ExplicitDiff)?;
    change_config_at(&root, name.as_encoded_bytes(), key, value, all, pattern)
}

pub(super) fn edit_named<T>(
    root: &crate::fsx::Anchor,
    file: &[u8],
    plan: impl FnOnce(&Config) -> Result<(Vec<Edit>, T), Error>,
    prerequisite: impl FnOnce(T) -> Result<(), Error>,
) -> Result<bool, Error> {
    let snapshot = read(root, file, LIMIT)?;
    let config = Config::parse(snapshot.clone().unwrap_or_default()).map_err(boxed)?;
    let (mut edits, effects) = plan(&config)?;
    if edits.is_empty() {
        return Ok(false);
    }
    edits.sort_by_key(|(range, _)| range.start);
    let mut bytes = Vec::new();
    let mut last = 0;
    for (range, replacement) in edits {
        bytes.extend_from_slice(&config.raw()[last..range.start]);
        bytes.extend_from_slice(&replacement);
        last = range.end;
    }
    bytes.extend_from_slice(&config.raw()[last..]);
    if bytes.len() > LIMIT {
        return Err(WorkflowError::Limit("repository config").into());
    }
    let candidate = Config::parse(bytes).map_err(boxed)?;
    let mut lock = LockFile::acquire_at(root, file, crate::fsx::FsyncComponent::Reference)?;
    if read(root, file, LIMIT)? != snapshot {
        return Err(WorkflowError::Conflict(file.to_vec()).into());
    }
    lock.write_all(candidate.raw())?;
    lock.sync_content()?;
    failpoint("config.before-publish")?;
    lock.confirm_ownership()?;
    if read(root, file, LIMIT)? != snapshot {
        return Err(WorkflowError::Conflict(file.to_vec()).into());
    }
    prerequisite(effects)?;
    if read(root, file, LIMIT)? != snapshot {
        return Err(WorkflowError::Conflict(file.to_vec()).into());
    }
    lock.publish_synced()?;
    Ok(true)
}

type Key<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);

fn split_key(key: &[u8]) -> Result<Key<'_>, Error> {
    if let Some((section, rest)) = split_once(key, b'.') {
        let (subsection, name) = rest
            .iter()
            .rposition(|&byte| byte == b'.')
            .map_or((None, rest), |i| (Some(&rest[..i]), &rest[i + 1..]));
        if valid_name(section)
            && valid_name(name)
            && key_first_byte(name[0])
            && subsection.is_none_or(|subsection| !subsection.iter().any(|b| b"\r\n\0".contains(b)))
        {
            return Ok((section, subsection, name));
        }
    }
    Err(WorkflowError::Malformed("config key").into())
}

fn split_once(value: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let i = value.iter().position(|&byte| byte == delimiter)?;
    Some((&value[..i], &value[i + 1..]))
}

fn valid_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().copied().all(key_name_byte)
}

fn matches(entry: &Entry, section: &[u8], subsection: Option<&[u8]>, name: &[u8]) -> bool {
    entry.section.eq_ignore_ascii_case(section)
        && entry.subsection.as_deref() == subsection
        && entry.name.eq_ignore_ascii_case(name)
}

pub(super) fn append(config: &Config, mut bytes: Vec<u8>) -> Edit {
    let end = config.raw().len();
    if end != 0 && !config.raw().ends_with(b"\n") {
        bytes.insert(0, b'\n');
    }
    (end..end, bytes)
}

pub(crate) fn header(section: &[u8], subsection: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let mut out = vec![b'['];
    out.extend_from_slice(section);
    if let Some(subsection) = subsection {
        out.push(b' ');
        out.extend_from_slice(&quote(subsection, false)?);
    }
    out.push(b']');
    Ok(out)
}

pub(crate) fn assignment(name: &[u8], value: &[u8]) -> Result<Vec<u8>, Error> {
    Ok([name, b" = ", &quote(value, true)?].concat())
}

fn quote(value: &[u8], escapes: bool) -> Result<Vec<u8>, Error> {
    let mut out = vec![b'"'];
    for &byte in value {
        match byte {
            0 | b'\r' => return Err(WorkflowError::Malformed("config value").into()),
            b'\n' if !escapes => return Err(WorkflowError::Malformed("config subsection").into()),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' if escapes => out.extend_from_slice(b"\\t"),
            8 if escapes => out.extend_from_slice(b"\\b"),
            b'\\' | b'"' => out.extend_from_slice(&[b'\\', byte]),
            _ => out.push(byte),
        }
    }
    out.push(b'"');
    Ok(out)
}

#[cfg(test)]
mod removal_tests {
    use super::*;
    #[test]
    fn repeated_section_expansion_is_bounded_during_planning() -> Result<(), Error> {
        let config = Config::parse(b"[m]\n".repeat(1024)).map_err(boxed)?;
        // A simple header adds three bytes for the brackets and newline.
        let mut name = vec![b'x'; LIMIT / 1024 - 3];
        assert_eq!(rename_section(&config, b"m", &name)?.len(), 1024);
        name.push(b'x');
        assert!(rename_section(&config, b"m", &name).is_err());
        Ok(())
    }

    #[test]
    fn section_matching_preserves_subsection_case() -> Result<(), Error> {
        for spelling in ["TEST", "test", "TeSt"] {
            for suffix in ["", ".with.dot", ".Mixed", ".mixed"] {
                let raw =
                    b"[test]\na=1\n[test \"with.dot\"]\nb=2\n[test \"Mixed\"]\nc=3\n".to_vec();
                let config = Config::parse(raw).map_err(boxed)?;
                let edits = section_edits(&config, format!("{spelling}{suffix}").as_bytes())?;
                assert_eq!(edits.len(), if suffix == ".mixed" { 0 } else { 2 });
            }
        }
        Ok(())
    }
}
