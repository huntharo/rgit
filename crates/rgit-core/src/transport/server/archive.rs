use std::io::{Read, Write};

use bstr::BStr;

use super::{Error, finish, line, open, packet_line_limit, sideband, wire};
use crate::{
    Repository,
    archive::ArchiveFormat,
    transport::{Cancellation, Options, SshService as Service, approve, daemon, local, ssh},
};

const MAX_ARGUMENTS: usize = 64;
const MAX_ARCHIVE: usize = 512 * 1024 * 1024;

/// Serve the upload-archive packet exchange on an already opened repository.
pub fn upload_archive(
    repo: &Repository,
    input: &mut impl Read,
    output: &mut impl Write,
) -> Result<(), Error> {
    let cancel = Cancellation::default();
    let args = wire::Reader::new(&cancel).lines(input)?;
    let result = (|| {
        let args = args
            .iter()
            .map(|arg| {
                arg.strip_prefix(b"argument ")
                    .ok_or(Error::Protocol("invalid upload-archive argument packet"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        archive(repo, &args)
    })();
    match result {
        Ok(bytes) => {
            line(output, b"ACK\n")?;
            finish(output)?;
            sideband(output, 1, &bytes, packet_line_limit())?;
            finish(output)
        }
        Err(_) => {
            line(output, b"NACK archive request rejected\n")?;
            finish(output)
        }
    }
}

fn archive(repo: &Repository, args: &[&[u8]]) -> Result<Vec<u8>, Error> {
    super::super::check_configuration(repo, false)?;
    validate_args(args)?;
    let mut format = ArchiveFormat::Tar;
    let mut prefix = b"".as_slice();
    let mut args = args.iter().copied();
    let mut options = true;
    let revision = loop {
        let arg = args
            .next()
            .ok_or(Error::Protocol("missing archive revision"))?;
        if options && arg == b"--" {
            options = false;
        } else if options && arg.starts_with(b"-") {
            if let Some(value) = arg.strip_prefix(b"--format=") {
                format = match value {
                    b"tar" => ArchiveFormat::Tar,
                    b"tar.gz" | b"tgz" => ArchiveFormat::TarGz,
                    b"zip" => ArchiveFormat::Zip,
                    _ => return Err(Error::Protocol("unknown remote archive format")),
                };
            } else if let Some(value) = arg.strip_prefix(b"--prefix=") {
                prefix = value;
            } else {
                return Err(Error::Protocol("unsupported remote archive option"));
            }
        } else {
            break arg;
        }
    };
    if !repo
        .config_bool("uploadarchive.allowunreachable")?
        .unwrap_or(false)
    {
        check_revision(repo, revision)?;
    }
    let mut paths: Vec<_> = args.collect();
    if paths.first() == Some(&b"--".as_slice()) {
        paths.remove(0);
    }
    let paths: Vec<_> = paths.into_iter().map(<[u8]>::to_vec).collect();
    crate::without_replace_objects(|| repo.archive(BStr::new(revision), prefix, &paths, format))
        .map_err(Into::into)
}

fn check_revision(repo: &Repository, revision: &[u8]) -> Result<(), Error> {
    let name = revision
        .split(|&byte| byte == b':')
        .next()
        .unwrap_or_default();
    let refs = local::list(repo, &Cancellation::default())?;
    for candidate in [
        name.to_vec(),
        [b"refs/", name].concat(),
        [b"refs/tags/", name].concat(),
        [b"refs/heads/", name].concat(),
        [b"refs/remotes/", name].concat(),
        [b"refs/remotes/", name, b"/HEAD"].concat(),
    ] {
        if refs
            .refs
            .iter()
            .any(|r| r.name == candidate && r.id.is_some())
        {
            // The generic resolver interprets literal object IDs before names.
            // A hex-looking short ref must not turn into an object lookup.
            if (4..=64).contains(&name.len()) && name.iter().all(u8::is_ascii_hexdigit) {
                break;
            }
            return Ok(());
        }
    }
    Err(Error::Protocol("archive revision must name a remote ref"))
}

fn validate_args(args: &[&[u8]]) -> Result<(), Error> {
    if args.len() > MAX_ARGUMENTS
        || args
            .iter()
            .any(|arg| arg.len() > packet_line_limit() - 14 || arg.iter().any(u8::is_ascii_control))
    {
        return Err(Error::Protocol("invalid remote archive arguments"));
    }
    Ok(())
}

/// Request an archive over a local endpoint or an injected external SSH runner.
pub fn archive_remote(
    source: Option<&Repository>,
    remote: &[u8],
    executable: Option<&[u8]>,
    args: &[&[u8]],
    options: &Options,
) -> Result<Vec<u8>, Error> {
    validate_args(args)?;
    let url = approve(source, remote, Service::Archive, options)?.url;
    if let Some(path) = local::path(&url)? {
        if executable.is_some_and(|name| {
            !matches!(
                name,
                b"git-upload-archive" | b"rgit-upload-archive" | b"rgit upload-archive"
            )
        }) {
            return Err(Error::Protocol(
                "local archive uses the built-in upload-archive service",
            ));
        }
        let path = options
            .directory
            .as_ref()
            .map_or(path.clone(), |dir| dir.join(&path));
        return archive(&open(&path)?, args);
    }
    if rgit_kernel::transport::scheme(&url) == Ok(rgit_kernel::transport::Scheme::Git) {
        if executable.is_some() {
            return Err(Error::Protocol(
                "git:// archive uses the daemon's upload-archive service",
            ));
        }
        return daemon::Daemon::new(&url, options)?.session(Service::Archive, |stream| {
            exchange(stream, args, &options.cancellation)
        });
    }
    if !ssh::is_ssh(&url) || options.ssh_runner.is_none() {
        return Err(Error::Protocol(
            "remote archive requires a local path, a git:// URL or an external SSH runner",
        ));
    }
    ssh::Ssh::new(&url, None, options, source)?.archive_session(executable, |stream| {
        exchange(stream, args, &options.cancellation)
    })
}

/// The client half of upload-archive: argument packets, then a sideband
/// archive bounded by `MAX_ARCHIVE`.
fn exchange(
    stream: &mut (impl Read + Write + ?Sized),
    args: &[&[u8]],
    cancellation: &Cancellation,
) -> Result<Vec<u8>, Error> {
    for &arg in args {
        line(stream, &[b"argument ", arg, b"\n"].concat())?;
    }
    finish(stream)?;
    let mut reader = wire::Reader::new(cancellation);
    if !matches!(reader.packet(stream)?, wire::Packet::Data(b"ACK\n"))
        || !matches!(reader.packet(stream)?, wire::Packet::Flush)
    {
        return Err(Error::Protocol("remote archive request rejected"));
    }
    let mut archive = Vec::new();
    loop {
        match reader.packet(stream)? {
            wire::Packet::Flush => return Ok(archive),
            wire::Packet::Data([1, data @ ..]) if archive.len() + data.len() <= MAX_ARCHIVE => {
                archive.extend_from_slice(data);
            }
            wire::Packet::Data([2, ..]) => {}
            wire::Packet::Data([3, ..]) => {
                return Err(Error::Protocol("remote archive generation failed"));
            }
            wire::Packet::Delimiter | wire::Packet::End | wire::Packet::Data(_) => {
                return Err(Error::Protocol(
                    "invalid or oversized remote archive response",
                ));
            }
        }
    }
}
