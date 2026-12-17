//! Command-scoped clean and smudge conversion. Process creation is injected.

mod protocol;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsString,
    fmt,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use crate::{
    BStr, Error, Repository,
    fsx::{Anchor, FileId, Root},
    store::{self, attributes::Attribute, config_stack},
};
use protocol::{Process, Reply};

pub const OUTPUT_LIMIT: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Clean,
    Smudge,
}

/// A full-duplex filter transport. Dropping it must release its resources.
pub trait Session: Read + Write {
    /// Stop a broken or aborted session without completing the protocol.
    fn cancel(&mut self);
}

pub trait Launcher {
    fn start(&self, repo: &store::Repository, command: &[u8]) -> io::Result<Box<dyn Session>>;

    fn run(
        &self,
        repo: &store::Repository,
        command: &[u8],
        path: &[u8],
        input: &[u8],
    ) -> io::Result<Vec<u8>>;
}

#[derive(Default)]
struct Driver {
    process: Option<Vec<u8>>,
    clean: Option<Vec<u8>>,
    smudge: Option<Vec<u8>>,
    required: bool,
    session: Option<Process>,
    aborted: bool,
}

struct Filters {
    launcher: Box<dyn Launcher>,
    directory: PathBuf,
    overrides: Vec<OsString>,
    repositories: HashMap<RepositoryKey, Drivers>,
}

struct Drivers {
    settings: BTreeMap<Vec<u8>, Driver>,
    trusted: bool,
}

impl Drivers {
    fn get(&mut self, name: &[u8], direction: Direction) -> Result<Option<&mut Driver>, Error> {
        let Some(driver) = self.settings.get_mut(name) else {
            return Ok(None);
        };
        if !self.trusted && (driver.process.is_some() || driver.command(direction).is_some()) {
            return Err(Error::UnsupportedCapability(
                "untrusted repository cannot supply executable filter configuration",
            ));
        }
        Ok(Some(driver))
    }
}

enum Outcome {
    Data(Vec<u8>),
    Delayed,
}

#[derive(Default)]
struct Pending<'a> {
    paths: BTreeMap<&'a [u8], &'static [u8]>,
    bytes: usize,
}
type RepositoryKey = (PathBuf, FileId, FileId, Option<FileId>);

thread_local! {
    static FILTERS: RefCell<Option<Filters>> = const { RefCell::new(None) };
}

/// Permit conversion during a synchronous operation on this thread. Each
/// nested scope owns its sessions and restores the previous scope on exit.
pub fn with_launcher<T>(
    directory: PathBuf,
    overrides: Vec<OsString>,
    launcher: impl Launcher + 'static,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Filters>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FILTERS.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(FILTERS.with(|slot| {
        slot.replace(Some(Filters {
            launcher: Box::new(launcher),
            directory,
            overrides,
            repositories: HashMap::new(),
        }))
    }));
    operation()
}

/// Checkout and its conversion drivers use the same command overrides.
pub(crate) fn checkout_config(repo: &store::Repository) -> Result<store::config::Config, Error> {
    FILTERS.with_borrow(|scope| {
        let entries = if let Some(scope) = scope {
            config_stack::load(&scope.directory, Some(repo), None, true, &scope.overrides)?
                .into_iter()
                .map(|setting| setting.entry)
                .collect()
        } else {
            std::iter::once(repo.config())
                .chain(repo.worktree_config())
                .flat_map(|config| config.entries().iter().cloned())
                .collect()
        };
        Ok(store::config::Config::from_entries(entries))
    })
}

pub(crate) fn enabled() -> bool {
    FILTERS.with(|slot| slot.borrow().is_some())
}

/// A named attribute without a configured driver is a pass-through. When
/// no launcher is installed, reject actual driver settings before checkout.
pub(crate) fn require_unconfigured<'a>(
    repo: &store::Repository,
    attributes: impl Iterator<Item = &'a Attribute>,
) -> Result<(), Error> {
    let mut drivers = None;
    for attribute in attributes {
        let name = match attribute {
            Attribute::Value(name) => name,
            Attribute::Set => {
                return Err(Error::UnsupportedCapability("checkout content conversion"));
            }
            _ => continue,
        };
        let drivers = match &mut drivers {
            Some(drivers) => drivers,
            slot => slot.insert(load(repo, repo.work_dir().unwrap_or(repo.git_dir()), &[])?),
        };
        if drivers.settings.contains_key(name.as_slice()) {
            return Err(Error::UnsupportedCapability("checkout content conversion"));
        }
    }
    Ok(())
}

/// Retire only the temporary checkout's drivers when its scope ends.
/// The filter child holds the worktree as its current directory, which
/// prevents both rename and cleanup on Windows.
pub(crate) struct TemporaryCheckout<'a>(pub(crate) &'a Path);

impl Drop for TemporaryCheckout<'_> {
    fn drop(&mut self) {
        FILTERS.with_borrow_mut(|scope| {
            if let Some(filters) = scope {
                filters
                    .repositories
                    .retain(|(git_dir, ..), _| git_dir != self.0);
            }
        });
    }
}

pub(crate) fn clean(
    repo: &store::Repository,
    attr: Option<&Attribute>,
    path: &[u8],
    input: &[u8],
) -> Result<Option<Vec<u8>>, Error> {
    convert(repo, attr, Direction::Clean, path, input)
}

pub(crate) fn convert(
    repo: &store::Repository,
    attr: Option<&Attribute>,
    direction: Direction,
    path: &[u8],
    input: &[u8],
) -> Result<Option<Vec<u8>>, Error> {
    let Some(Attribute::Value(name)) = attr else {
        return Ok(None);
    };
    with_drivers(repo, |launcher, drivers| {
        let Some(driver) = drivers.get(name, direction)? else {
            return Ok(None);
        };
        match driver.convert(launcher, repo, direction, path, input, false) {
            Ok(Outcome::Data(data)) => Ok(Some(data)),
            Ok(Outcome::Delayed) => Err(Error::UnsupportedCapability(
                "unexpected delayed filter result",
            )),
            Err(error) => driver.failure(name, path, error).map(|()| None),
        }
    })
}

pub(crate) struct Smudge<'a> {
    pub(crate) path: &'a [u8],
    pub(crate) driver: Vec<u8>,
    pub(crate) input: &'a [u8],
    pub(crate) retry_input: &'static [u8],
}

pub(crate) fn smudge_batch<'a>(
    repo: &store::Repository,
    requests: impl IntoIterator<Item = Smudge<'a>>,
    mut budget: usize,
) -> Result<BTreeMap<&'a [u8], Vec<u8>>, Error> {
    let mut result = BTreeMap::new();
    smudge_each(repo, requests, |path, data| {
        record(&mut result, &mut budget, path, data)
    })?;
    Ok(result)
}

/// Drain delayed replies without retaining the output of earlier paths.
pub(crate) fn smudge_each<'a>(
    repo: &store::Repository,
    requests: impl IntoIterator<Item = Smudge<'a>>,
    mut accept: impl FnMut(&'a [u8], Vec<u8>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut requests = requests.into_iter().peekable();
    if requests.peek().is_none() {
        return Ok(());
    }
    with_drivers(repo, |launcher, drivers| {
        let mut pending: BTreeMap<Vec<u8>, Pending<'_>> = BTreeMap::new();
        for Smudge {
            path,
            driver: name,
            input,
            retry_input,
        } in requests
        {
            let Some(driver) = drivers.get(&name, Direction::Smudge)? else {
                continue;
            };
            match driver.convert(launcher, repo, Direction::Smudge, path, input, true) {
                Ok(Outcome::Data(data)) => accept(path, data)?,
                Ok(Outcome::Delayed) => {
                    let queue = pending.entry(name).or_default();
                    if queue.paths.insert(path, retry_input).is_none() {
                        queue.bytes += path.len();
                    }
                }
                Err(error) => {
                    driver.failure(&name, path, error)?;
                    if driver.session.is_none() {
                        pending.remove(&name);
                    }
                }
            }
        }
        for (name, mut queue) in pending {
            let driver = drivers
                .settings
                .get_mut(&name)
                .ok_or(Error::UnsupportedCapability(
                    "missing delayed filter driver",
                ))?;
            while let Some(session) = driver.session.as_mut() {
                let available = match queue.available(session) {
                    Ok(available) => available,
                    Err(error) => {
                        driver.stop();
                        driver.failure(
                            &name,
                            queue.paths.first_key_value().map_or(b"", |(&path, _)| path),
                            error,
                        )?;
                        break;
                    }
                };
                if available.is_empty() {
                    break;
                }
                for path in available {
                    let (path, retry_input) = queue.paths.remove_entry(path.as_slice()).ok_or(
                        Error::UnsupportedCapability("missing delayed filter pathname"),
                    )?;
                    queue.bytes -= path.len();
                    match driver.convert(
                        launcher,
                        repo,
                        Direction::Smudge,
                        path,
                        retry_input,
                        false,
                    ) {
                        Ok(Outcome::Data(data)) => accept(path, data)?,
                        Ok(Outcome::Delayed) => {
                            return Err(Error::UnsupportedCapability(
                                "unexpected delayed filter result",
                            ));
                        }
                        Err(error) => {
                            driver.failure(&name, path, error)?;
                            if driver.session.is_none() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })
}

impl Pending<'_> {
    fn available(&self, session: &mut Process) -> io::Result<Vec<Vec<u8>>> {
        let available = session.available(self.paths.len(), self.bytes)?;
        if available.is_empty() && !self.paths.is_empty() {
            return Err(failed("filter omitted delayed paths"));
        }
        let mut seen = BTreeSet::new();
        for path in &available {
            if !self.paths.contains_key(path.as_slice()) || !seen.insert(path) {
                return Err(failed("filter listed an unexpected delayed path"));
            }
        }
        Ok(available)
    }
}

fn record<'a>(
    output: &mut BTreeMap<&'a [u8], Vec<u8>>,
    budget: &mut usize,
    path: &'a [u8],
    data: Vec<u8>,
) -> Result<(), Error> {
    *budget = budget
        .checked_sub(data.len())
        .ok_or(Error::UnsupportedCapability(
            "checkout filter output exceeds byte limit",
        ))?;
    output.insert(path, data);
    Ok(())
}

fn with_drivers<T: Default>(
    repo: &store::Repository,
    f: impl FnOnce(&dyn Launcher, &mut Drivers) -> Result<T, Error>,
) -> Result<T, Error> {
    FILTERS.with(|slot| {
        let mut scope = slot
            .try_borrow_mut()
            .map_err(|_| Error::UnsupportedCapability("recursive filter invocation"))?;
        let Some(filters) = scope.as_mut() else {
            return Ok(T::default());
        };
        let key = (
            repo.git_dir().to_owned(),
            repo.git_anchor().id()?,
            repo.shared().id()?,
            repo.worktree_anchor().map(Anchor::id).transpose()?,
        );
        let drivers = match filters.repositories.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(load(repo, &filters.directory, &filters.overrides)?)
            }
        };
        f(filters.launcher.as_ref(), drivers)
    })
}

fn load(
    repo: &store::Repository,
    directory: &Path,
    overrides: &[OsString],
) -> Result<Drivers, Error> {
    let settings = config_stack::load(directory, Some(repo), None, true, overrides)?;
    let directories = config_stack::safe_directories(&settings)?;
    let wrapper = Repository {
        inner: repo.clone(),
    };
    let mut drivers = BTreeMap::<_, Driver>::new();
    for setting in settings {
        let entry = setting.entry;
        if entry.section.as_ref() != b"filter" {
            continue;
        }
        let Some(name) = entry.subsection.as_ref() else {
            continue;
        };
        let driver = drivers.entry(name.to_vec()).or_default();
        let slot = match entry.name.as_slice() {
            b"clean" => &mut driver.clean,
            b"smudge" => &mut driver.smudge,
            b"process" => &mut driver.process,
            b"required" => {
                driver.required = store::config::boolean(&entry)?;
                continue;
            }
            _ => continue,
        };
        *slot = Some(
            entry
                .value
                .ok_or(store::Error::Malformed("missing filter command value"))?,
        );
    }
    let has_executable = drivers.values().any(|driver| {
        driver.process.is_some() || driver.clean.is_some() || driver.smudge.is_some()
    });
    let trusted = has_executable
        && wrapper
            .execution_trusted(&directories)
            .map_err(|error| Error::Other(Box::new(error)))?;
    Ok(Drivers {
        settings: drivers,
        trusted,
    })
}

impl Driver {
    fn command(&self, direction: Direction) -> Option<&[u8]> {
        match direction {
            Direction::Clean => self.clean.as_deref(),
            Direction::Smudge => self.smudge.as_deref(),
        }
    }

    fn convert(
        &mut self,
        launcher: &dyn Launcher,
        repo: &store::Repository,
        direction: Direction,
        path: &[u8],
        input: &[u8],
        delay: bool,
    ) -> io::Result<Outcome> {
        if let Some(command) = &self.process {
            if self.aborted {
                return Err(failed("filter previously aborted"));
            }
            if self.session.is_none() {
                confirm_roots(repo).map_err(io::Error::other)?;
                self.session = Some(Process::start(launcher.start(repo, command)?)?);
            }
            let session = self
                .session
                .as_mut()
                .ok_or_else(|| failed("filter session did not start"))?;
            if !session.supports(direction) {
                return Err(failed("filter did not negotiate requested capability"));
            }
            match session.convert(direction, path, input, delay) {
                Ok(Reply::Data(data)) => Ok(Outcome::Data(data)),
                Ok(Reply::Delayed) => Ok(Outcome::Delayed),
                Ok(Reply::Error) => Err(failed("filter reported an error")),
                Ok(Reply::Abort) => {
                    self.aborted = true;
                    self.stop();
                    Err(failed("filter aborted"))
                }
                Err(error) => {
                    self.stop();
                    Err(error)
                }
            }
        } else {
            let command = self
                .command(direction)
                .ok_or_else(|| failed("filter command is missing"))?;
            confirm_roots(repo).map_err(io::Error::other)?;
            launcher.run(repo, command, path, input).map(Outcome::Data)
        }
    }

    fn stop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.cancel();
        }
    }

    fn failure(&self, driver: &[u8], path: &[u8], source: io::Error) -> Result<(), Error> {
        if self.required {
            return Err(Error::Other(Box::new(Required {
                driver: driver.to_vec(),
                path: path.to_vec(),
                source,
            })));
        }
        Ok(())
    }
}

fn confirm_roots(repo: &store::Repository) -> Result<(), Error> {
    for (anchor, root) in [
        (Some(repo.git_anchor()), Root::GitDir),
        (Some(repo.shared()), Root::CommonDir),
        (repo.worktree_anchor(), Root::Worktree),
    ] {
        if let Some(anchor) = anchor
            && Anchor::open(anchor.display_path(), root)?.id()? != anchor.id()?
        {
            return Err(Error::UnsupportedCapability(
                "repository roots changed before filter launch",
            ));
        }
    }
    Ok(())
}

fn failed(message: &'static str) -> io::Error {
    io::Error::other(message)
}

#[derive(Debug)]
struct Required {
    driver: Vec<u8>,
    path: Vec<u8>,
    source: io::Error,
}

impl fmt::Display for Required {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "required filter {:?} failed for {:?}: {}",
            BStr::new(&self.driver),
            BStr::new(&self.path),
            self.source
        )
    }
}

impl std::error::Error for Required {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}
