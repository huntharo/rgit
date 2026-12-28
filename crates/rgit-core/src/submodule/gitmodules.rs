//! Strict `.gitmodules` model: parse, validate and serialize module records.
//!
//! The file is untrusted repository content. Every name, path and URL is
//! validated before any caller can use it to name a directory, contact a
//! remote or build an argument. Settings that could select an executable
//! (`update = !command`) are refused rather than ignored.
use crate::inspection::{InspectionObjects, store_corrupt};
use crate::store::config::Config;
use crate::{BStr, Error, ObjectKind, Repository};

use super::{GITLINK, MODULE_LIMIT};

pub(crate) const GITMODULES: &[u8] = b".gitmodules";

/// How changes inside a checked-out submodule affect status and diff.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum IgnoreSubmodules {
    /// Report new commits, modified tracked content and untracked files.
    #[default]
    None,
    /// Ignore untracked files inside the submodule.
    Untracked,
    /// Ignore all worktree changes; report only a different checked-out commit.
    Dirty,
    /// Ignore every change to the gitlink, including staged changes.
    All,
}

impl IgnoreSubmodules {
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        match value.to_ascii_lowercase().as_slice() {
            b"none" => Ok(Self::None),
            b"untracked" => Ok(Self::Untracked),
            b"dirty" => Ok(Self::Dirty),
            b"all" => Ok(Self::All),
            _ => Err(Error::UnsupportedCapability("submodule ignore value")),
        }
    }
}

/// The configured way `submodule update` integrates the recorded commit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModuleUpdate {
    #[default]
    Checkout,
    Merge,
    Rebase,
    None,
}

impl ModuleUpdate {
    /// Parse a configured strategy. A `!command` strategy is always refused:
    /// it would run a repository-selected program.
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        if value.starts_with(b"!") {
            return Err(Error::UnsupportedCapability("submodule update command"));
        }
        match value {
            b"checkout" => Ok(Self::Checkout),
            b"merge" => Ok(Self::Merge),
            b"rebase" => Ok(Self::Rebase),
            b"none" => Ok(Self::None),
            _ => Err(Error::UnsupportedCapability("submodule update strategy")),
        }
    }

    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Checkout => b"checkout",
            Self::Merge => b"merge",
            Self::Rebase => b"rebase",
            Self::None => b"none",
        }
    }
}

/// One validated `[submodule "<name>"]` section.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleEntry {
    pub name: Vec<u8>,
    pub path: Option<Vec<u8>>,
    pub url: Option<Vec<u8>>,
    pub branch: Option<Vec<u8>>,
    pub update: Option<ModuleUpdate>,
    pub ignore: Option<IgnoreSubmodules>,
    pub shallow: Option<bool>,
}

/// Validated module records in file order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GitModules {
    pub modules: Vec<ModuleEntry>,
}

/// Where to read `.gitmodules` from.
#[derive(Clone, Copy, Debug)]
pub enum GitModulesSource<'a> {
    /// The worktree file, falling back to the index when it is absent.
    Worktree,
    /// The stage-zero index entry.
    Index,
    /// The top-level entry of a revision's tree.
    Revision(&'a BStr),
}

enum UrlPolicy {
    Validate,
    Discard,
}

impl GitModules {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        Self::parse_with_urls(bytes, UrlPolicy::Validate)
    }

    fn parse_with_urls(bytes: &[u8], urls: UrlPolicy) -> Result<Self, Error> {
        let config = Config::parse(bytes.to_vec())?;
        let mut modules: Vec<ModuleEntry> = Vec::new();
        // Name to record index: one lookup per entry keeps parsing linear in
        // untrusted repository content (PWR-504).
        let mut by_name = std::collections::HashMap::<&[u8], usize>::new();
        for entry in config.entries() {
            if !entry.section.eq_ignore_ascii_case(b"submodule") {
                // Git never consults other sections of this file.
                continue;
            }
            let name = entry
                .subsection
                .as_deref()
                .ok_or_else(|| store_corrupt("Missing submodule name"))?;
            validate_name(name)?;
            let index = *by_name.entry(name).or_insert_with(|| {
                modules.push(ModuleEntry {
                    name: name.to_vec(),
                    ..ModuleEntry::default()
                });
                modules.len() - 1
            });
            let module = &mut modules[index];
            let value = entry.value.as_deref();
            let text = || value.ok_or_else(|| store_corrupt("Missing .gitmodules value"));
            match entry.name.to_ascii_lowercase().as_slice() {
                b"path" => {
                    let path = text()?;
                    validate_path(path)?;
                    if module.path.replace(path.to_vec()).is_some() {
                        return Err(store_corrupt("Duplicate submodule path setting"));
                    }
                }
                b"url" if matches!(urls, UrlPolicy::Discard) => {}
                b"url" => {
                    let url = text()?;
                    validate_url(url)?;
                    module.url = Some(url.to_vec());
                }
                b"branch" => {
                    let branch = text()?;
                    validate_branch(branch)?;
                    module.branch = Some(branch.to_vec());
                }
                b"update" => module.update = Some(ModuleUpdate::parse(text()?)?),
                b"ignore" => module.ignore = Some(IgnoreSubmodules::parse(text()?)?),
                b"shallow" => {
                    module.shallow = Some(super::active_value(value)?);
                }
                // Other keys, such as fetchRecurseSubmodules, carry no
                // executable or path authority and are left to their readers.
                _ => {}
            }
        }
        let mut paths: Vec<&[u8]> = modules
            .iter()
            .filter_map(|module| module.path.as_deref())
            .collect();
        paths.sort_unstable();
        if paths.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(store_corrupt("Duplicate submodule path"));
        }
        Ok(Self { modules })
    }

    /// Serialize the records in Git's tab-indented layout.
    pub fn serialize(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        for module in &self.modules {
            validate_name(&module.name)?;
            out.extend_from_slice(b"[submodule \"");
            for &byte in &module.name {
                if matches!(byte, b'"' | b'\\') {
                    out.push(b'\\');
                }
                out.push(byte);
            }
            out.extend_from_slice(b"\"]\n");
            let mut field = |key: &[u8], value: &[u8]| {
                out.push(b'\t');
                out.extend_from_slice(key);
                out.extend_from_slice(b" = ");
                write_value(&mut out, value);
                out.push(b'\n');
            };
            if let Some(path) = &module.path {
                validate_path(path)?;
                field(b"path", path);
            }
            if let Some(url) = &module.url {
                validate_url(url)?;
                field(b"url", url);
            }
            if let Some(branch) = &module.branch {
                validate_branch(branch)?;
                field(b"branch", branch);
            }
            if let Some(update) = module.update {
                field(b"update", update.as_bytes());
            }
            if let Some(ignore) = module.ignore {
                field(
                    b"ignore",
                    match ignore {
                        IgnoreSubmodules::None => b"none",
                        IgnoreSubmodules::Untracked => b"untracked",
                        IgnoreSubmodules::Dirty => b"dirty",
                        IgnoreSubmodules::All => b"all",
                    },
                );
            }
            if let Some(shallow) = module.shallow {
                field(b"shallow", if shallow { b"true" } else { b"false" });
            }
        }
        Ok(out)
    }

    pub fn by_path(&self, path: &[u8]) -> Option<&ModuleEntry> {
        self.modules
            .iter()
            .find(|module| module.path.as_deref() == Some(path))
    }

    pub fn by_name(&self, name: &[u8]) -> Option<&ModuleEntry> {
        self.modules.iter().find(|module| module.name == name)
    }
}

pub(crate) fn write_value(out: &mut Vec<u8>, value: &[u8]) {
    let quote = value.first().is_some_and(u8::is_ascii_whitespace)
        || value.last().is_some_and(u8::is_ascii_whitespace)
        || value.iter().any(|byte| matches!(byte, b';' | b'#'));
    if quote {
        out.push(b'"');
    }
    for &byte in value {
        match byte {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            b'\t' => out.extend_from_slice(b"\\t"),
            _ => out.push(byte),
        }
    }
    if quote {
        out.push(b'"');
    }
}

/// A module name selects a directory below `modules/`. Refuse traversal,
/// option-like spellings, separators that differ by platform and control
/// bytes in addition to the general repository path rules.
pub fn validate_name(name: &[u8]) -> Result<(), Error> {
    validate_components(name)
}

/// A module path selects a worktree directory and must not alias metadata.
pub fn validate_path(path: &[u8]) -> Result<(), Error> {
    validate_components(path)?;
    if path
        .split(|&byte| byte == b'/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(GITMODULES))
    {
        return Err(Error::InvalidPath(path.to_vec()));
    }
    Ok(())
}

fn validate_components(value: &[u8]) -> Result<(), Error> {
    if rgit_kernel::path::validate_path(value).is_err()
        || value.split(|&byte| byte == b'/').any(|part| {
            part.starts_with(b"-")
                || part
                    .iter()
                    .any(|&byte| byte.is_ascii_control() || byte == 0x7f)
        })
    {
        return Err(Error::InvalidPath(value.to_vec()));
    }
    Ok(())
}

/// Admit local paths, SSH shorthand and HTTP(S), SSH and file URLs. Refuse
/// helper syntax (`<transport>::`), option-like values, encoded CR/LF and
/// control bytes.
pub fn validate_url(value: &[u8]) -> Result<(), Error> {
    let refused = || Error::UnsupportedCapability("unsafe .gitmodules URL");
    if value.is_empty()
        || value.starts_with(b"-")
        || value
            .iter()
            .any(|&byte| byte.is_ascii_control() || byte == 0x7f)
        || value
            .windows(3)
            .any(|w| w[0] == b'%' && w[1] == b'0' && matches!(w[2], b'a' | b'A' | b'd' | b'D'))
    {
        return Err(refused());
    }
    let colon = value.iter().position(|&byte| byte == b':');
    if let Some(colon) = colon {
        let (left, right) = value.split_at(colon);
        if right.starts_with(b"://") {
            let scheme = left.to_ascii_lowercase();
            let rest = &right[3..];
            if !matches!(scheme.as_slice(), b"https" | b"http" | b"ssh" | b"file")
                || rest.is_empty()
                || rest.starts_with(b"-")
            {
                return Err(refused());
            }
            if scheme.as_slice() != b"file" {
                let authority = rest
                    .split(|&byte| matches!(byte, b'/' | b'?' | b'#'))
                    .next()
                    .unwrap_or(rest);
                if authority.is_empty()
                    || authority.starts_with(b"-")
                    || authority.iter().filter(|&&byte| byte == b'@').count() > 1
                {
                    return Err(refused());
                }
                if let Some(at) = authority.iter().position(|&byte| byte == b'@') {
                    let host = &authority[at + 1..];
                    if host.is_empty() || host.starts_with(b"-") {
                        return Err(refused());
                    }
                }
            }
        } else if (!left.contains(&b'/') && right.starts_with(b"::"))
            || left.is_empty()
            || right.len() == 1
            // SSH shorthand: an empty host, multiple `@` boundaries, or
            // `user@-option`, would name an option or ambiguous host.
            || (!left.contains(&b'/')
                && (left.iter().filter(|&&byte| byte == b'@').count() > 1
                    || left
                        .rsplit(|&byte| byte == b'@')
                        .next()
                        .is_some_and(|host| host.is_empty() || host.starts_with(b"-"))))
        {
            return Err(refused());
        }
    }
    Ok(())
}

/// `.` follows the superproject branch; anything else is a branch name.
pub fn validate_branch(branch: &[u8]) -> Result<(), Error> {
    if branch == b"." {
        return Ok(());
    }
    if branch.starts_with(b"-") {
        return Err(Error::InvalidRefName(branch.to_vec()));
    }
    rgit_kernel::refname::validate_refname(&[b"refs/heads/", branch].concat()).map_err(Error::from)
}

impl Repository {
    /// Read and validate `.gitmodules` from the worktree, index or a revision.
    /// A missing file yields no modules. A symlink or non-blob entry is
    /// refused because Git never follows a link for this file.
    pub fn gitmodules(&self, source: GitModulesSource<'_>) -> Result<GitModules, Error> {
        match self.gitmodules_bytes(source)? {
            Some(bytes) => GitModules::parse(&bytes),
            None => Ok(GitModules::default()),
        }
    }

    /// Gitlink inspection never accesses a remote. Discard URL values entirely
    /// so these records cannot supply an unvalidated transport address.
    pub(super) fn gitlink_metadata(
        &self,
        source: GitModulesSource<'_>,
    ) -> Result<GitModules, Error> {
        match self.gitmodules_bytes(source)? {
            Some(bytes) => GitModules::parse_with_urls(&bytes, UrlPolicy::Discard),
            None => Ok(GitModules::default()),
        }
    }

    pub(crate) fn gitmodules_bytes(
        &self,
        source: GitModulesSource<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let common = self.common_anchor()?;
        match source {
            GitModulesSource::Worktree => {
                let wt = self.worktree_anchor()?;
                if let Some(meta) = wt.lstat(GITMODULES)? {
                    if !matches!(meta.kind, crate::fsx::Kind::File { .. }) {
                        return Err(Error::UnsupportedCapability(
                            "symlinked or special .gitmodules",
                        ));
                    }
                    return crate::store::read_optional(&wt, GITMODULES, MODULE_LIMIT)
                        .map_err(Error::from);
                }
                self.gitmodules_bytes(GitModulesSource::Index)
            }
            GitModulesSource::Index => {
                let index = self.index_entries()?;
                let Some(entry) = index
                    .iter()
                    .find(|entry| entry.path == GITMODULES && entry.stage == 0)
                else {
                    return Ok(None);
                };
                self.gitmodules_blob(&common, entry.mode, entry.id)
                    .map(Some)
            }
            GitModulesSource::Revision(revision) => {
                let id = self.resolve(revision)?;
                let db = self.inner.object_database()?;
                let (_, tree) = db.peel(id.oid(), rgit_kernel::oid::ObjectKind::Tree)?;
                let Some(entry) = crate::inspection::decode_tree(&tree.data, self.object_hash())?
                    .into_iter()
                    .find(|entry| entry.name == GITMODULES)
                else {
                    return Ok(None);
                };
                let mode = match entry.mode {
                    rgit_kernel::tree::TreeMode::File => 0o100644,
                    rgit_kernel::tree::TreeMode::Executable => 0o100755,
                    rgit_kernel::tree::TreeMode::Symlink => 0o120000,
                    rgit_kernel::tree::TreeMode::Gitlink => GITLINK,
                    rgit_kernel::tree::TreeMode::Tree => 0o040000,
                };
                self.gitmodules_blob(&common, mode, entry.oid.into())
                    .map(Some)
            }
        }
    }

    fn gitmodules_blob(
        &self,
        common: &crate::fsx::Anchor,
        mode: u32,
        id: crate::ObjectId,
    ) -> Result<Vec<u8>, Error> {
        if !matches!(mode, 0o100644 | 0o100755) {
            return Err(Error::UnsupportedCapability(
                "symlinked or special .gitmodules",
            ));
        }
        let (kind, data) = InspectionObjects::new(self, common)?.read(id)?;
        if kind != ObjectKind::Blob || data.len() > MODULE_LIMIT {
            return Err(store_corrupt("Invalid .gitmodules blob"));
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Result = std::result::Result<(), Box<dyn std::error::Error>>;

    /// PWR-504 n/8n probe: `.gitmodules` comes from untrusted repository
    /// content and is parsed by `status` and `diff`. Each entry used to scan
    /// every record before it (O(n^2) in the number of sections); with a
    /// name index the parse grows linearly. Linear growth is about 8x here,
    /// quadratic about 64x; the best of three runs absorbs timer noise.
    #[test]
    fn parse_scales_linearly_in_module_count() -> Result {
        let fixture = |count: usize| {
            let mut bytes = Vec::new();
            for index in 0..count {
                bytes.extend_from_slice(
                    format!(
                        "[submodule \"module-{index:06}\"]\n\tpath = deps/m{index:06}\n\turl = ../m{index:06}.git\n"
                    )
                    .as_bytes(),
                );
            }
            bytes
        };
        let time = |bytes: &[u8], count: usize| -> std::result::Result<f64, Error> {
            let mut best = f64::MAX;
            for _ in 0..3 {
                let start = std::time::Instant::now();
                let parsed = GitModules::parse(bytes)?;
                best = best.min(start.elapsed().as_secs_f64());
                assert_eq!(parsed.modules.len(), count);
            }
            Ok(best)
        };
        let (small, large) = (2_000, 16_000);
        let small_time = time(&fixture(small), small)?;
        let large_time = time(&fixture(large), large)?;
        let ratio = large_time / small_time.max(1e-6);
        assert!(
            ratio < 24.0,
            "8x modules took {ratio:.1}x as long ({small_time:.4}s -> {large_time:.4}s)"
        );
        Ok(())
    }

    #[test]
    fn parse_serialize_round_trip() -> Result {
        let modules = GitModules {
            modules: vec![
                ModuleEntry {
                    name: b"lib/a".to_vec(),
                    path: Some(b"deps/a b".to_vec()),
                    url: Some(b"../a.git".to_vec()),
                    branch: Some(b".".to_vec()),
                    update: Some(ModuleUpdate::Rebase),
                    ignore: Some(IgnoreSubmodules::Dirty),
                    shallow: Some(true),
                },
                ModuleEntry {
                    name: b"q\"uote".to_vec(),
                    path: Some(b"q".to_vec()),
                    url: Some(b"https://example.invalid/x;y".to_vec()),
                    ..ModuleEntry::default()
                },
            ],
        };
        let bytes = modules.serialize()?;
        assert_eq!(GitModules::parse(&bytes)?, modules);
        Ok(())
    }

    #[test]
    fn executable_and_unknown_strategies_are_refused() {
        for (value, ok) in [
            ("checkout", true),
            ("merge", true),
            ("rebase", true),
            ("none", true),
            ("!rm -rf /", false),
            ("!", false),
            ("Checkout", false),
            ("", false),
        ] {
            let bytes = format!("[submodule \"a\"]\n\tpath = a\n\tupdate = \"{value}\"\n");
            assert_eq!(GitModules::parse(bytes.as_bytes()).is_ok(), ok, "{value:?}");
        }
    }

    #[test]
    fn name_and_url_hazards_are_refused() {
        for name in [
            "..", "a/../b", "-a", "a/-b", "a\\b", ".git", "a/.GIT", "a\u{1}b", "/abs",
        ] {
            assert!(validate_name(name.as_bytes()).is_err(), "{name:?}");
        }
        for url in [
            "-oProxyCommand=x",
            "ssh://-oProxyCommand=x/y",
            "git@-oProxyCommand=x:y",
            "ext::sh -c x",
            "a\u{7f}b",
        ] {
            assert!(validate_url(url.as_bytes()).is_err(), "{url:?}");
        }
        assert!(validate_path(b".gitmodules/x").is_err());
        assert!(validate_path(b".GITMODULES").is_err());
        assert!(
            GitModules::parse(b"[submodule \"a\"]\n\tpath = x\n[submodule \"b\"]\n\tpath = x\n")
                .is_err()
        );
    }

    /// Seeded property check over hazard-heavy byte strings: every accepted
    /// name or path satisfies the confinement invariants checked by an
    /// independent model, and every accepted record round-trips.
    #[test]
    fn accepted_values_are_confined_and_round_trip() -> Result {
        const ALPHABET: &[u8] = b"ab.-/\\: \t\"Git@~1\0\x7f\x1b";
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let confined = |value: &[u8]| {
            !value.is_empty()
                && !value.starts_with(b"/")
                && value.split(|&byte| byte == b'/').all(|part| {
                    !part.is_empty()
                        && part != b"."
                        && part != b".."
                        && !part.starts_with(b"-")
                        && !part.eq_ignore_ascii_case(b".git")
                        && !part.ends_with(b".")
                        && !part.iter().any(|&byte| {
                            byte < 0x20 || byte == 0x7f || byte == b'\\' || byte == b':'
                        })
                })
        };
        let mut accepted = 0;
        for _ in 0..20_000 {
            let length = 1 + (next() % 12) as usize;
            let value: Vec<u8> = (0..length)
                .map(|_| ALPHABET[(next() % ALPHABET.len() as u64) as usize])
                .collect();
            if validate_name(&value).is_ok() {
                assert!(confined(&value), "{value:?}");
                accepted += 1;
                let record = GitModules {
                    modules: vec![ModuleEntry {
                        name: value.clone(),
                        path: validate_path(&value).is_ok().then(|| value.clone()),
                        url: validate_url(&value).is_ok().then(|| value.clone()),
                        ..ModuleEntry::default()
                    }],
                };
                assert_eq!(
                    GitModules::parse(&record.serialize()?)?,
                    record,
                    "{value:?}"
                );
            }
            if validate_path(&value).is_ok() {
                assert!(confined(&value), "{value:?}");
            }
            if validate_url(&value).is_ok() {
                assert!(!value.starts_with(b"-"), "{value:?}");
                assert!(
                    !value.iter().any(|&byte| byte < 0x20 || byte == 0x7f),
                    "{value:?}"
                );
            }
        }
        assert!(accepted > 100, "{accepted}");
        Ok(())
    }
}
