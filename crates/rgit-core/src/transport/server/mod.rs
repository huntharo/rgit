//! Git services on caller-provided byte streams.

mod archive;
mod http_backend;
mod receive;
mod upload;

pub use archive::{archive_remote, upload_archive};
pub use http_backend::{
    DEFAULT_MAX_REQUEST_BYTES, HttpBackendEnv, HttpBackendResponse, http_backend,
};
pub use receive::{ReceiveHook, ReceiveHookCall, ReceiveHooks, receive_pack};
pub use upload::{Protocol, ServiceMode, upload_pack};

use std::{io::Write, path::Path};

use rgit_kernel::pktline;

use super::{Error, wire};
use crate::{Repository, store};

/// Open only the requested endpoint, without discovering an enclosing repository.
pub fn open(path: &Path) -> Result<Repository, Error> {
    let repo = Repository {
        inner: store::Repository::open_transport(path)?,
    };
    super::quarantine::check_store(&repo)?;
    Ok(repo)
}

pub fn may_try_git_suffix(error: &Error) -> bool {
    matches!(
        error,
        Error::Store(error) if matches!(
            error.as_ref(),
            store::Error::NotRepository(_)
        ) || matches!(error.as_ref(), store::Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
    )
}

/// Effective repository configuration including active CLI `-c` overrides.
fn effective_config<'a>(
    repo: &'a Repository,
    overrides: &'a Option<std::sync::Arc<crate::store::config::Config>>,
) -> impl Iterator<Item = &'a crate::store::config::Entry> {
    super::configuration(repo).chain(
        overrides
            .as_deref()
            .into_iter()
            .flat_map(crate::store::config::Config::entries),
    )
}

/// Ordered service and transfer.hideRefs rules. With no namespace
/// rewriting the stripped name and the full (^) name are identical.
#[derive(Default)]
pub(super) struct HiddenRefs(Vec<Vec<u8>>);

impl HiddenRefs {
    pub(super) fn receive_rule(&mut self, entry: &store::config::Entry) -> Result<bool, Error> {
        if !matches!(entry.section.as_ref(), b"transfer" | b"receive")
            || entry.subsection.is_some()
            || entry.name != b"hiderefs"
        {
            return Ok(false);
        }
        self.0.push(
            entry
                .value
                .clone()
                .ok_or(Error::Protocol("missing hideRefs value"))?,
        );
        Ok(true)
    }

    pub(super) fn rejection(&self, name: &[u8], delete: bool) -> Option<&'static str> {
        self.is_hidden(name).then_some(if delete {
            "deny deleting a hidden ref"
        } else {
            "deny updating a hidden ref"
        })
    }

    pub(super) fn is_hidden(&self, name: &[u8]) -> bool {
        for rule in self.0.iter().rev() {
            let allow = rule.starts_with(b"!");
            let rule = rule.strip_prefix(b"!").unwrap_or(rule);
            let mut prefix = rule.strip_prefix(b"^").unwrap_or(rule);
            while let Some(rest) = prefix.strip_suffix(b"/") {
                prefix = rest;
            }
            if prefix.is_empty() {
                continue;
            }
            if name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            {
                return !allow;
            }
        }
        false
    }
}

fn session_id(repo: &Repository) -> Result<Option<String>, Error> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    if !repo.config_bool("transfer.advertisesid")?.unwrap_or(false) {
        return Ok(None);
    }
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Ok(Some(format!(
        "session-id=rgit-{:x}-{:x}-{:x}",
        timestamp.as_nanos(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )))
}

fn valid_sid(cap: &[u8]) -> bool {
    cap.strip_prefix(b"session-id=")
        .is_some_and(|v| !v.is_empty() && v.len() <= 4096 && v.iter().all(u8::is_ascii_graphic))
}

fn line(out: &mut (impl Write + ?Sized), data: &[u8]) -> Result<(), Error> {
    let mut packet = Vec::with_capacity(data.len() + 4);
    pktline::append(&mut packet, data)?;
    out.write_all(&packet)?;
    Ok(())
}

fn sideband(
    out: &mut (impl Write + ?Sized),
    band: u8,
    data: &[u8],
    packet_limit: usize,
) -> Result<(), Error> {
    let mut packet = Vec::with_capacity(packet_limit);
    packet.push(band);
    for chunk in data.chunks(packet_limit - 5) {
        packet.truncate(1);
        packet.extend_from_slice(chunk);
        line(out, &packet)?;
    }
    Ok(())
}

fn finish(out: &mut (impl Write + ?Sized)) -> Result<(), Error> {
    out.write_all(b"0000")?;
    out.flush()?;
    Ok(())
}

fn packet_line_limit() -> usize {
    pktline::MAX_PACKET
}
