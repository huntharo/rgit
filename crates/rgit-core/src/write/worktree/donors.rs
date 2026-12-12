//! Read worktree registrations without listing HEADs or opening every
//! administrative directory. An unusable registration affects only itself.
use super::*;

pub(in super::super) const MARKER: &[u8] = b"reflink-source";

pub(in super::super) type RootPair = (Anchor, Anchor);

fn open_root(path: &Path) -> Result<Anchor, Error> {
    // Unlike the user's own repository root, a donor path can come from
    // registration data. Refuse symlinks in its leading directories too.
    #[cfg(unix)]
    {
        let rel = path.strip_prefix("/").map_err(boxed)?;
        Anchor::open(Path::new("/"), Root::Worktree)?.sub(&native_bytes(rel.as_os_str())?)
    }
    #[cfg(not(unix))]
    Anchor::open(path, Root::Worktree)
}

fn linked(registry: &Anchor, name: &[u8]) -> Option<RootPair> {
    if name.starts_with(PRIVATE) || validate_component(name).is_err() {
        return None;
    }
    let admin = registry.sub(name).ok()?;
    let raw = read(&admin, GITDIR, PATH_LIMIT).ok()??;
    let dotgit = pointer_path(admin.display_path(), &raw).ok()?;
    if dotgit.file_name()? != ".git" {
        return None;
    }
    let wt = open_root(dotgit.parent()?).ok()?;
    validate_link(&wt, &admin).ok()?;
    Some((wt, admin))
}

pub(in super::super) fn main(repo: &LocalRepository) -> Option<RootPair> {
    let (path, bare) = repo.main_path().ok()?;
    if bare {
        return None;
    }
    Some((open_root(&path).ok()?, repo.common.clone()))
}

/// Only the requested registration is read. A path resolves through its
/// .git pointer and must round-trip through the common directory.
pub(in super::super) fn marker(repo: &LocalRepository, path: &Path) -> Result<Vec<u8>, Error> {
    let invalid = || WorkflowError::Malformed("reflink source worktree");
    if path == Path::new(".") {
        return Ok(b".".to_vec());
    }
    let raw = native_bytes(path.as_os_str())?;
    let name = raw.strip_prefix(b"worktrees/").unwrap_or(&raw);
    if validate_component(name).is_ok() && linked(&repo.common.sub(WORKTREES)?, name).is_some() {
        return Ok(super::super::branch::join(WORKTREES, name));
    }
    let path = if path.is_absolute() {
        normalize(path)?
    } else {
        normalize(&repo.workdir()?.display_path().join(path))?
    };
    let wt = open_root(&path)?;
    if let Some((main, _)) = main(repo)
        && main.id()? == wt.id()?
    {
        return Ok(b".".to_vec());
    }
    let gitfile = read(&wt, DOTGIT, PATH_LIMIT)?.ok_or_else(invalid)?;
    let admin = pointer_path(
        &path,
        gitfile.strip_prefix(b"gitdir: ").ok_or_else(invalid)?,
    )?;
    let name = native_bytes(admin.file_name().ok_or_else(invalid)?)?;
    let (registered, admin) = linked(&repo.common.sub(WORKTREES)?, &name).ok_or_else(invalid)?;
    validate_link(&wt, &admin)?;
    if registered.id()? != wt.id()? {
        return Err(invalid().into());
    }
    Ok(super::super::branch::join(WORKTREES, &name))
}

pub(in super::super) fn pinned(repo: &LocalRepository, marker: &[u8]) -> Option<RootPair> {
    if marker == b"." {
        main(repo)
    } else {
        linked(
            &repo.common.sub(WORKTREES).ok()?,
            marker.strip_prefix(b"worktrees/")?,
        )
    }
}

pub(in super::super) fn alternates(common: Anchor) -> impl Iterator<Item = RootPair> {
    std::iter::once_with(move || {
        #[cfg(all(feature = "failpoints", debug_assertions))]
        crate::fsx::observe_io("cow-linked-scan", 1);
        let registry = common.sub(WORKTREES).ok()?;
        let mut entries = registry.read_dir_types(b"").ok()?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Some(entries.into_iter().filter_map(move |(name, kind)| {
            if kind != Kind::Dir {
                return None;
            }
            linked(&registry, &name)
        }))
    })
    .flatten()
    .flatten()
}
