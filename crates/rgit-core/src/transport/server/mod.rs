//! Git services on caller-provided byte streams.

mod archive;
mod receive;
mod upload;

pub use archive::{archive_remote, upload_archive};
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
