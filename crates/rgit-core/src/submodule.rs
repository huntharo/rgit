//! Inspect gitlinks in the index without running helpers or opening a remote.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use crate::describe::DescribeOptions;
use crate::fsx::{Anchor, Kind};
use crate::inspection::store_corrupt;
use crate::store::config::Config;
use crate::{BStr, Error, ObjectId, Repository};

mod gitmodules;
mod summary;
pub(crate) mod worktree;

pub(crate) use gitmodules::write_value;
pub(crate) use summary::{GitlinkChange, empty_tree};
pub use summary::{SubmoduleFormat, SubmoduleSummary};

pub use gitmodules::{
    GitModules, GitModulesSource, IgnoreSubmodules, ModuleEntry, ModuleUpdate, validate_branch,
    validate_name, validate_path, validate_url,
};

pub(crate) const GITLINK: u32 = 0o160000;
pub(crate) const MODULE_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmoduleState {
    Uninitialized,
    Clean,
    Different,
    Unmerged,
}

pub struct SubmoduleStatus {
    pub state: SubmoduleState,
    pub id: ObjectId,
    pub indexed: Option<ObjectId>,
    pub recorded: Option<ObjectId>,
    pub path: Vec<u8>,
    pub description: Option<Vec<u8>>,
}

impl Repository {
    /// Locate the enclosing worktree that has this repository as a gitlink.
    pub fn superproject_worktree(&self) -> Result<Option<PathBuf>, Error> {
        let Some(worktree) = self.work_dir() else {
            return Ok(None);
        };
        for parent in worktree.ancestors().skip(1) {
            let root = Anchor::open(parent, crate::fsx::Root::Worktree)?;
            if root.lstat(b".git")?.is_none() {
                continue;
            }
            let enclosing = Self::discover_queries(parent)?;
            let prefix = worktree
                .strip_prefix(parent)
                .map_err(|error| Error::Other(Box::new(error)))?;
            let mut path = Vec::new();
            for part in prefix.components() {
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(native_bytes(part.as_os_str())?);
            }
            return Ok(enclosing
                .index_entries()?
                .iter()
                .any(|entry| entry.mode == GITLINK && entry.path == path)
                .then(|| parent.to_path_buf()));
        }
        Ok(None)
    }

    pub fn submodule_default_remote(&self, path: &[u8]) -> Result<Vec<u8>, Error> {
        crate::submodule::validate_path(path)?;
        let child = open_child(&self.worktree_anchor()?, &self.common_anchor()?, path)?
            .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
        Ok(child.default_module_remote()?.to_vec())
    }

    pub(crate) fn default_module_remote(&self) -> Result<&[u8], Error> {
        let config = self.inner.config();
        if let Some(reference) = self.inner.head_reference()?.0
            && let Some(branch) = reference.strip_prefix(b"refs/heads/")
            && let Some(remote) = config
                .get(b"branch", Some(branch), b"remote")
                .and_then(|entry| entry.value.as_deref())
        {
            return Ok(remote);
        }
        let mut remotes = config
            .entries()
            .iter()
            .filter(|entry| entry.section.as_ref() == b"remote" && entry.name == b"url")
            .filter_map(|entry| entry.subsection.as_deref());
        if let Some(only) = remotes.next()
            && remotes.all(|name| name == only)
        {
            return Ok(only);
        }
        Ok(b"origin")
    }

    pub fn submodule_status(&self, recursive: bool) -> Result<Vec<SubmoduleStatus>, Error> {
        self.submodule_status_with(recursive, false)
    }

    /// With `cached`, report and describe the commit recorded in the index
    /// rather than the checked-out commit.
    pub fn submodule_status_with(
        &self,
        recursive: bool,
        cached: bool,
    ) -> Result<Vec<SubmoduleStatus>, Error> {
        let mut result = Vec::new();
        self.inspect_submodules(recursive, cached, &[], 0, &mut result)?;
        Ok(result)
    }

    fn inspect_submodules(
        &self,
        recursive: bool,
        cached: bool,
        prefix: &[u8],
        depth: usize,
        result: &mut Vec<SubmoduleStatus>,
    ) -> Result<(), Error> {
        if depth > 64 {
            return Err(crate::store::Error::Limit("nested submodules").into());
        }
        let wt = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let index = self.index_entries()?;
        let data = self
            .gitmodules_bytes(GitModulesSource::Worktree)?
            .unwrap_or_default();
        let modules = module_paths(data)?;
        if !index.iter().any(|entry| entry.mode == GITLINK) {
            return Ok(());
        }
        let recorded: BTreeMap<_, _> = if let Some(id) = self.inner.head_id()? {
            self.tree_entries_at(&common, id.into())?
                .into_iter()
                .filter(|entry| entry.mode == GITLINK)
                .map(|entry| (entry.path, entry.id))
                .collect()
        } else {
            BTreeMap::new()
        };
        for entries in index.chunk_by(|a, b| a.path == b.path) {
            let Some(entry) = entries.iter().find(|entry| entry.mode == GITLINK) else {
                continue;
            };
            let path = [prefix, &entry.path].concat();
            let recorded = recorded.get(&entry.path).copied();
            if entries.iter().any(|entry| entry.stage != 0) {
                result.push(SubmoduleStatus {
                    state: SubmoduleState::Unmerged,
                    id: ObjectId::null(self.object_hash()),
                    indexed: None,
                    recorded,
                    path,
                    description: None,
                });
                continue;
            }
            let name = modules
                .get(&entry.path)
                .ok_or_else(|| store_corrupt("No .gitmodules mapping for gitlink"))?;
            let child = if self.submodule_active(name, &entry.path)? {
                open_child(&wt, &common, &entry.path)?
            } else {
                None
            };
            let head = child
                .as_ref()
                .map(|repo| repo.inner.head_id())
                .transpose()?
                .flatten()
                .map(ObjectId::from);
            let (state, id) = match head {
                None => (SubmoduleState::Uninitialized, entry.id),
                Some(id) if id == entry.id => (SubmoduleState::Clean, id),
                Some(id) => (SubmoduleState::Different, id),
            };
            let (id, description) = match (&child, head) {
                (Some(repo), Some(_)) if cached => {
                    let present = repo.has_module_commit(entry.id)?;
                    let description = if present {
                        Some(repo.submodule_description(entry.id)?)
                    } else {
                        None
                    };
                    (entry.id, description)
                }
                (Some(repo), Some(head)) => (id, Some(repo.submodule_description(head)?)),
                _ => (id, None),
            };
            if recursive
                && head.is_some()
                && let Some(repo) = child
            {
                let prefix = [&path[..], b"/"].concat();
                result.push(SubmoduleStatus {
                    state,
                    id,
                    indexed: Some(entry.id),
                    recorded,
                    path,
                    description,
                });
                repo.inspect_submodules(true, cached, &prefix, depth + 1, result)?;
            } else {
                result.push(SubmoduleStatus {
                    state,
                    id,
                    indexed: Some(entry.id),
                    recorded,
                    path,
                    description,
                });
            }
        }
        Ok(())
    }

    pub(crate) fn submodule_active(&self, name: &[u8], path: &[u8]) -> Result<bool, Error> {
        let configs = self
            .inner
            .worktree_config()
            .into_iter()
            .chain(std::iter::once(self.inner.config()));
        if let Some(entry) = configs
            .clone()
            .find_map(|config| config.get(b"submodule", Some(name), b"active"))
        {
            return active_value(entry.value.as_deref());
        }
        if let Some(selected) = self.submodule_active_pattern(path)? {
            return Ok(selected);
        }
        Ok(configs
            .clone()
            .any(|config| config.get(b"submodule", Some(name), b"url").is_some()))
    }

    /// Evaluate `submodule.active` pathspecs, if any are set.
    pub(crate) fn submodule_active_pattern(&self, path: &[u8]) -> Result<Option<bool>, Error> {
        let configs = self
            .inner
            .worktree_config()
            .into_iter()
            .chain(std::iter::once(self.inner.config()));
        let patterns: Vec<_> = configs
            .flat_map(Config::entries)
            .filter(|entry| {
                entry.section.as_ref() == b"submodule"
                    && entry.subsection.is_none()
                    && entry.name == b"active"
            })
            .map(|entry| entry.value.clone().unwrap_or_default())
            .collect();
        if patterns.is_empty() {
            return Ok(None);
        }
        crate::pathspec::Pathspecs::new(&patterns)?
            .matches_directory(path)
            .map(Some)
    }

    fn submodule_description(&self, id: ObjectId) -> Result<Vec<u8>, Error> {
        let hex = id.to_string();
        let opts = DescribeOptions {
            tags: true,
            ..Default::default()
        };
        if let Some(description) = self.try_describe(Some(BStr::new(hex.as_bytes())), &opts)? {
            return Ok(description);
        }
        if self.inner.head_id()? == Some(id.oid())
            && let Some(name) = self.symbolic_reference(b"HEAD", false)?
        {
            return Ok(name.strip_prefix(b"refs/").unwrap_or(&name).to_vec());
        }
        if let Some(reference) = self
            .inner
            .query_refs(
                |name| name.starts_with(b"refs/heads/") || name.starts_with(b"refs/remotes/"),
                true,
            )?
            .into_iter()
            .find(|reference| reference.oid == id.oid())
        {
            return Ok(reference
                .name
                .strip_prefix(b"refs/")
                .unwrap_or(&reference.name)
                .to_vec());
        }
        let all_opts = DescribeOptions {
            all: true,
            ..Default::default()
        };
        if let Some(description) = self.try_describe(Some(BStr::new(hex.as_bytes())), &all_opts)? {
            return Ok(description);
        }
        Ok(self.abbreviate(id)?.into_bytes())
    }
}

pub(crate) fn active_value(value: Option<&[u8]>) -> Result<bool, Error> {
    let Some(value) = value else {
        return Ok(true);
    };
    match value.to_ascii_lowercase().as_slice() {
        b"true" | b"yes" | b"on" => Ok(true),
        b"" | b"false" | b"no" | b"off" => Ok(false),
        _ => std::str::from_utf8(value)
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .map(|value| value != 0)
            .ok_or_else(|| store_corrupt("Invalid submodule active Boolean")),
    }
}

pub(crate) fn module_paths(bytes: Vec<u8>) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
    Ok(GitModules::parse(&bytes)?
        .modules
        .into_iter()
        .filter_map(|module| module.path.map(|path| (path, module.name)))
        .collect())
}

pub(crate) fn open_child(
    wt: &Anchor,
    common: &Anchor,
    path: &[u8],
) -> Result<Option<Repository>, Error> {
    match wt.lstat(path)?.map(|meta| meta.kind) {
        None => return Ok(None),
        Some(Kind::Dir) => {}
        Some(_) => return Err(Error::InvalidPath(path.to_vec())),
    }
    let child = wt.sub(path)?;
    let git = match child.lstat(b".git")?.map(|meta| meta.kind) {
        None => return Ok(None),
        Some(Kind::Dir) => child.sub(b".git")?,
        Some(Kind::File { .. }) => {
            let marker = crate::store::read_optional(&child, b".git", 65536)?
                .ok_or_else(|| store_corrupt("Missing submodule gitdir marker"))?;
            let pointer = marker
                .strip_prefix(b"gitdir: ")
                .ok_or_else(|| store_corrupt("Invalid submodule gitdir marker"))?;
            let pointer = pointer.strip_suffix(b"\n").unwrap_or(pointer);
            let pointer = bytes_path(pointer.strip_suffix(b"\r").unwrap_or(pointer))?;
            let target = gitdir_path(child.display_path().join(pointer))?;
            let modules = gitdir_path(common.display_path().join("modules"))?;
            // Compare whole components only. Never follow the marker through
            // the ambient filesystem, even to canonicalize its target.
            let mut relative = target.components();
            let outside = || store_corrupt("Submodule gitdir points outside modules");
            for expected in modules.components() {
                let actual = relative.next().ok_or_else(outside)?;
                if actual != expected
                    && !(cfg!(windows)
                        && actual
                            .as_os_str()
                            .eq_ignore_ascii_case(expected.as_os_str()))
                {
                    return Err(outside());
                }
            }
            if relative.as_path().as_os_str().is_empty() {
                return Err(outside());
            }
            let mut name = b"modules".to_vec();
            for part in relative {
                name.push(b'/');
                name.extend_from_slice(native_bytes(part.as_os_str())?);
            }
            common.sub(&name)?
        }
        Some(_) => return Err(Error::InvalidPath(path.to_vec())),
    };
    Ok(Some(Repository {
        inner: crate::store::Repository::open_submodule(git, child)?,
    }))
}

fn gitdir_path(path: PathBuf) -> Result<PathBuf, Error> {
    #[cfg(windows)]
    let path = {
        let bytes = crate::fsx::git_path_spelling(path.into_os_string().into_encoded_bytes(), true);
        bytes_path(&bytes)?.to_owned()
    };
    lexical_absolute(&path)
}

pub(crate) fn lexical_absolute(path: &Path) -> Result<PathBuf, Error> {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir if !result.pop() => {
                return Err(store_corrupt("Invalid submodule gitdir path"));
            }
            Component::ParentDir | Component::CurDir => {}
            part => result.push(part),
        }
    }
    Ok(result)
}

#[cfg(unix)]
pub(crate) fn bytes_path(bytes: &[u8]) -> Result<&Path, Error> {
    use std::os::unix::ffi::OsStrExt;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
pub(crate) fn bytes_path(bytes: &[u8]) -> Result<&Path, Error> {
    Ok(Path::new(std::str::from_utf8(bytes).map_err(|_| {
        store_corrupt("Invalid native submodule path")
    })?))
}

#[cfg(unix)]
pub(crate) fn native_bytes(value: &std::ffi::OsStr) -> Result<&[u8], Error> {
    use std::os::unix::ffi::OsStrExt;
    Ok(value.as_bytes())
}

#[cfg(not(unix))]
pub(crate) fn native_bytes(value: &std::ffi::OsStr) -> Result<&[u8], Error> {
    value
        .to_str()
        .map(str::as_bytes)
        .ok_or_else(|| store_corrupt("Invalid native submodule path"))
}

#[cfg(test)]
mod tests {
    use super::{
        GitModules, IgnoreSubmodules, ModuleEntry, ModuleUpdate, active_value, module_paths,
        validate_branch, validate_name, validate_path, validate_url,
    };

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[(self.next() as usize) % items.len()]
        }
    }

    #[test]
    fn module_path_and_url_policy_matrix() {
        let paths = [
            ("modules/normal", true),
            ("dep", true),
            ("nested/space dir", true),
            ("", false),
            ("../escape", false),
            ("/absolute", false),
            ("nested/../../escape", false),
            (".git", false),
            ("dep/.GIT/config", false),
            ("dep/.git.", false),
            ("dep/GIT~1/config", false),
            ("-option", false),
            ("dep//inner", false),
            ("dep/./inner", false),
            ("dep/.git:stream", false),
            ("dep/..\\\\escape", false),
        ];
        let urls = [
            ("https://example.invalid/x", true),
            ("http://example.invalid/x", true),
            ("ssh://git@example.invalid/x", true),
            ("git@example.invalid:x", true),
            ("../peer", true),
            ("/local/peer", true),
            ("literal-path", true),
            ("", false),
            ("-option", false),
            ("file:///tmp/repo", true),
            ("git://example.invalid/repo", false),
            ("ftp://example.invalid/repo", false),
            ("ext::literal", false),
            ("fd::7", false),
            ("https://", false),
            ("https://example.invalid/hello\\nworld", false),
        ];
        for (path, path_ok) in paths {
            for (url, url_ok) in urls {
                let bytes = format!("[submodule \"dep\"]\npath = \"{path}\"\nurl = \"{url}\"\n")
                    .into_bytes();
                assert_eq!(
                    module_paths(bytes).is_ok(),
                    path_ok && url_ok,
                    "{path:?} {url:?}"
                );
            }
        }
    }

    #[test]
    fn validate_url_blocks_host_injection_encoded_newlines_and_allows_case_schemes() {
        // Security boundaries: option-like host after `@`, encoded CR/LF, helpers.
        for bad in [
            b"ssh://user@-oProxyCommand=evil/repo".as_slice(),
            b"ssh://-oProxyCommand=evil/repo",
            b"https://user@-host/repo",
            b"https://user@-evil?@ok",
            b"ssh://user@-oProxyCommand=evil?@ok",
            b"ssh://user@-oProxyCommand=evil#@ok",
            b"ssh://u@-oProxyCommand=evil@host/r",
            b"u@-oProxyCommand=evil@host:repo",
            b"https://user@/repo",
            b"ssh://user@/repo",
            b"user@-oProxyCommand=evil:repo",
            b"https://example.invalid/a%0ab",
            b"https://example.invalid/a%0Ab",
            b"https://example.invalid/a%0db",
            b"https://example.invalid/a%0Db",
            b"../peer%0aevil",
            b"ext::sh -c evil",
            b"fd::3",
            b"git::https://example.invalid/repo",
            b"-oProxyCommand=evil",
            b"https://example.invalid/\x7f",
        ] {
            assert!(
                validate_url(bad).is_err(),
                "URL must be refused: {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        // Valid URLs including uppercase schemes and local paths containing `::`.
        for good in [
            b"HTTPS://example.invalid/org/repo".as_slice(),
            b"HTTP://example.invalid/org/repo",
            b"SSH://git@example.invalid/org/repo",
            b"FILE:///srv/repos/sub.git",
            b"./dir/a::b",
            b"../peer/sub",
            b"git@example.invalid:org/repo.git",
            b"https://example.invalid/a%20b",
        ] {
            assert!(
                validate_url(good).is_ok(),
                "URL must be accepted: {:?}",
                String::from_utf8_lossy(good)
            );
        }
    }

    #[test]
    fn validators_and_parsers_enforce_security_and_edge_cases() {
        assert!(validate_branch(b".").is_ok());
        assert!(validate_branch(b"main").is_ok());
        assert!(validate_branch(b"feature/sub-1").is_ok());
        assert!(validate_branch(b"-dash").is_err());
        assert!(validate_branch(b"bad..name").is_err());
        assert!(validate_branch(b"").is_err());

        assert!(validate_path(b".gitmodules").is_err());
        assert!(validate_path(b".GITMODULES/sub").is_err());
        assert!(validate_path(b"vendor/lib").is_ok());
        assert!(validate_name(b"vendor/lib").is_ok());
        assert!(validate_name(b"vendor/-lib").is_err());
        assert!(validate_name(b"vendor/..").is_err());

        assert_eq!(
            ModuleUpdate::parse(b"checkout").ok(),
            Some(ModuleUpdate::Checkout)
        );
        assert_eq!(
            ModuleUpdate::parse(b"merge").ok(),
            Some(ModuleUpdate::Merge)
        );
        assert_eq!(
            ModuleUpdate::parse(b"rebase").ok(),
            Some(ModuleUpdate::Rebase)
        );
        assert_eq!(ModuleUpdate::parse(b"none").ok(), Some(ModuleUpdate::None));
        assert!(ModuleUpdate::parse(b"!sh -c evil").is_err());
        assert!(ModuleUpdate::parse(b"unknown").is_err());

        assert_eq!(
            IgnoreSubmodules::parse(b"NONE").ok(),
            Some(IgnoreSubmodules::None)
        );
        assert_eq!(
            IgnoreSubmodules::parse(b"Untracked").ok(),
            Some(IgnoreSubmodules::Untracked)
        );
        assert_eq!(
            IgnoreSubmodules::parse(b"dirty").ok(),
            Some(IgnoreSubmodules::Dirty)
        );
        assert_eq!(
            IgnoreSubmodules::parse(b"ALL").ok(),
            Some(IgnoreSubmodules::All)
        );
        assert!(IgnoreSubmodules::parse(b"bogus").is_err());

        assert_eq!(active_value(None).ok(), Some(true));
        assert_eq!(active_value(Some(b"true")).ok(), Some(true));
        assert_eq!(active_value(Some(b"false")).ok(), Some(false));
        assert_eq!(active_value(Some(b"1")).ok(), Some(true));
        assert_eq!(active_value(Some(b"0")).ok(), Some(false));
        assert!(active_value(Some(b"maybe")).is_err());
    }

    #[test]
    fn property_gitmodules_serialize_parse_roundtrip_lf_and_crlf() -> Result<(), crate::Error> {
        let names = ["m0", "libs/core", "nested/space mod", "mod_alpha"];
        let urls = [
            "../peer",
            "./local/sub",
            "https://example.invalid/org/repo.git",
            "HTTPS://example.invalid/Case/Repo",
            "ssh://git@example.invalid/team/repo",
            "git@example.invalid:org/sub.git",
            "https://example.invalid/has#hash",
            "https://example.invalid/has;semi",
        ];
        let branches: &[Option<&[u8]>] = &[None, Some(b"."), Some(b"main"), Some(b"release/v1")];
        let updates = [
            None,
            Some(ModuleUpdate::Checkout),
            Some(ModuleUpdate::Merge),
            Some(ModuleUpdate::Rebase),
            Some(ModuleUpdate::None),
        ];
        let ignores = [
            None,
            Some(IgnoreSubmodules::None),
            Some(IgnoreSubmodules::Untracked),
            Some(IgnoreSubmodules::Dirty),
            Some(IgnoreSubmodules::All),
        ];
        let shallows = [None, Some(true), Some(false)];

        let mut rng = SplitMix64(0x9892_50B0_0001);
        for _ in 0..80 {
            let count = 1 + (rng.next() as usize % names.len());
            let mut modules = Vec::with_capacity(count);
            for (idx, name) in names.iter().take(count).enumerate() {
                modules.push(ModuleEntry {
                    name: name.as_bytes().to_vec(),
                    path: Some(format!("p{idx}/{name}").into_bytes()),
                    url: Some(rng.pick(&urls).as_bytes().to_vec()),
                    branch: rng.pick(branches).map(<[u8]>::to_vec),
                    update: *rng.pick(&updates),
                    ignore: *rng.pick(&ignores),
                    shallow: *rng.pick(&shallows),
                });
            }
            let gm = GitModules { modules };
            let encoded = gm.serialize()?;
            assert_eq!(GitModules::parse(&encoded)?, gm);
            // CRLF variant must parse identically.
            let crlf: Vec<u8> = encoded
                .iter()
                .flat_map(|&b| {
                    if b == b'\n' {
                        vec![b'\r', b'\n']
                    } else {
                        vec![b]
                    }
                })
                .collect();
            assert_eq!(GitModules::parse(&crlf)?, gm);
        }
        Ok(())
    }
}
