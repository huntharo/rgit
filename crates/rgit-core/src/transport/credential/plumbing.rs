use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{
    fsx::{Anchor, Kind, Root},
    store::config_stack::{Setting, home},
    write::{LockFile, native_bytes},
};

use super::{
    CREDENTIAL_LIMIT, CredentialOperation, CredentialRunner, Error, Exchange, decode, fields,
};

const STORE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct Credential {
    protocol: Option<String>,
    host: Option<String>,
    path: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

impl Credential {
    pub fn read(input: impl Read) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        input
            .take(CREDENTIAL_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let mut record = Self::default();
        for (key, value) in fields(bytes)? {
            match key {
                b"protocol" => record.protocol = Some(value.to_owned()),
                b"host" => record.host = Some(value.to_owned()),
                b"path" => record.path = Some(value.to_owned()),
                b"username" => record.username = Some(value.to_owned()),
                b"password" => record.password = Some(value.to_owned()),
                b"url" => record = Self::from_url(value)?,
                _ => {}
            }
        }
        Ok(record)
    }

    fn from_url(url: &str) -> Result<Self, Error> {
        let (protocol, rest) = url
            .split_once("://")
            .filter(|(protocol, _)| valid_protocol(protocol))
            .ok_or(Error::Protocol("invalid credential URL"))?;
        let (authority, path) = rest.split_once('/').map_or((rest, None), |(host, path)| {
            (host, Some(path.trim_matches('/')).filter(|p| !p.is_empty()))
        });
        let (auth, host) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(auth, host)| (Some(auth), host));
        let (username, password) = auth.map_or((None, None), |auth| {
            auth.split_once(':')
                .map_or((Some(auth), None), |(user, pass)| (Some(user), Some(pass)))
        });
        Ok(Self {
            protocol: Some(protocol.to_owned()),
            host: Some(decode(host)?),
            path: path.map(decode).transpose()?,
            username: username.map(decode).transpose()?,
            password: password.map(decode).transpose()?,
        })
    }

    fn valid_context(&self) -> bool {
        self.protocol.as_deref().is_some_and(valid_protocol)
            && (self.host.is_some() || self.path.is_some())
    }

    pub(super) fn complete(&self) -> bool {
        self.valid_context() && self.username.is_some() && self.password.is_some()
    }

    pub(super) fn matches(&self, stored: &Self) -> bool {
        [
            (&self.protocol, &stored.protocol),
            (&self.host, &stored.host),
            (&self.path, &stored.path),
            (&self.username, &stored.username),
            (&self.password, &stored.password),
        ]
        .into_iter()
        .all(|(pattern, target)| pattern.is_none() || pattern == target)
    }

    pub(super) fn scope(&self) -> Self {
        Self {
            password: None,
            ..self.clone()
        }
    }

    pub(super) fn has_selector(&self) -> bool {
        self.protocol.is_some()
            || self.host.is_some()
            || self.path.is_some()
            || self.username.is_some()
            || self.password.is_some()
    }

    pub(super) fn reply(&self) -> Vec<u8> {
        let mut reply = Vec::new();
        for (key, value) in [
            (b"username=".as_slice(), self.username.as_deref()),
            (b"password=", self.password.as_deref()),
        ] {
            if let Some(value) = value {
                reply.extend_from_slice(key);
                reply.extend_from_slice(value.as_bytes());
                reply.push(b'\n');
            }
        }
        reply
    }

    fn url(&self) -> Result<Vec<u8>, Error> {
        let protocol = self
            .protocol
            .as_deref()
            .filter(|p| valid_protocol(p))
            .ok_or(Error::Protocol("missing credential protocol"))?;
        let mut bytes = protocol.as_bytes().to_vec();
        bytes.extend_from_slice(b"://");
        encode(
            &mut bytes,
            self.username.as_deref().unwrap_or_default(),
            false,
        );
        bytes.push(b':');
        encode(
            &mut bytes,
            self.password.as_deref().unwrap_or_default(),
            false,
        );
        bytes.push(b'@');
        encode(&mut bytes, self.host.as_deref().unwrap_or_default(), false);
        if let Some(path) = &self.path {
            bytes.push(b'/');
            encode(&mut bytes, path, true);
        }
        bytes.push(b'\n');
        Ok(bytes)
    }
}

fn valid_protocol(protocol: &str) -> bool {
    protocol
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && protocol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
}

fn encode(out: &mut Vec<u8>, value: &str, path: bool) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || b"-._~".contains(&byte)
            || (path && b"/:@!$&'()*+,;=".contains(&byte))
        {
            out.push(byte);
        } else {
            out.extend_from_slice(&[
                b'%',
                HEX[usize::from(byte >> 4)],
                HEX[usize::from(byte & 15)],
            ]);
        }
    }
}

/// Process a plumbing request using the usual layered helper configuration.
pub fn credential(
    record: Credential,
    settings: &[Setting],
    runner: &dyn CredentialRunner,
    operation: CredentialOperation,
) -> Result<Vec<u8>, Error> {
    if !record.valid_context() {
        return Err(Error::Protocol(
            "credential requires protocol and host or path",
        ));
    }
    // A complete fill echoes its input, including the HTTP path. Helper
    // lookup settings only apply when there is a lookup to perform.
    let passthrough = matches!(operation, CredentialOperation::Get) && record.complete();
    let had_host = record.host.is_some();
    let mut exchange = Exchange {
        helpers: Vec::new(),
        protocol: record.protocol.unwrap_or_default(),
        host: record.host.unwrap_or_default(),
        path: record.path,
        username: record.username,
        password: record.password,
        quit: false,
    };
    if !passthrough {
        exchange.configure(settings)?;
    }
    match operation {
        CredentialOperation::Get => {
            if !exchange.fill(runner)? {
                return Err(Error::Protocol(
                    "credential helper chain returned no credentials",
                ));
            }
            let mut bytes = exchange.input()?;
            bytes.pop();
            if !had_host {
                let start = bytes
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(0, |i| i + 1);
                if bytes[start..].starts_with(b"host=\n") {
                    bytes.drain(start..start + b"host=\n".len());
                }
            }
            Ok(bytes)
        }
        CredentialOperation::Store => {
            if exchange.username.is_some() && exchange.password.is_some() {
                exchange.notify(runner, operation)?;
            }
            Ok(Vec::new())
        }
        CredentialOperation::Erase => {
            exchange.notify(runner, operation)?;
            Ok(Vec::new())
        }
    }
}

fn default_files() -> Vec<PathBuf> {
    let home = home();
    let xdg = crate::environment::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".config")));
    home.into_iter()
        .map(|path| path.join(".git-credentials"))
        .chain(xdg.into_iter().map(|path| path.join("git/credentials")))
        .collect()
}

/// Query or update credential-store's plaintext URL files.
pub fn credential_store(
    path: Option<&Path>,
    operation: CredentialOperation,
    record: &Credential,
) -> Result<Vec<u8>, Error> {
    let paths = path.map_or_else(default_files, |path| vec![path.to_owned()]);
    match operation {
        CredentialOperation::Get => {
            if !record.has_selector() {
                return Ok(Vec::new());
            }
            for path in &paths {
                if let Some((anchor, name)) = location(path)?
                    && let Some(bytes) = read(&anchor, &name)?
                    && let Some(credential) = bytes
                        .split(|&byte| byte == b'\n')
                        .filter_map(parse_url)
                        .find(|entry| entry.complete() && record.matches(entry))
                {
                    return Ok(credential.reply());
                }
            }
        }
        CredentialOperation::Store if record.complete() => {
            for path in &paths {
                if let Some((anchor, name)) = location(path)?
                    && anchor.lstat(&name)?.is_some()
                {
                    rewrite(&anchor, &name, &record.scope(), Some(record))?;
                    return Ok(Vec::new());
                }
            }
            let first = paths
                .first()
                .ok_or(Error::Protocol("no credential-store location"))?;
            let (anchor, name) =
                location(first)?.ok_or(Error::Protocol("credential-store parent is missing"))?;
            rewrite(&anchor, &name, &record.scope(), Some(record))?;
        }
        CredentialOperation::Erase if record.has_selector() => {
            for path in &paths {
                if let Some((anchor, name)) = location(path)?
                    && anchor.lstat(&name)?.is_some()
                {
                    rewrite(&anchor, &name, record, None)?;
                }
            }
        }
        CredentialOperation::Store | CredentialOperation::Erase => {}
    }
    Ok(Vec::new())
}

fn parse_url(line: &[u8]) -> Option<Credential> {
    let line = super::field(line).ok()?;
    Credential::from_url(line).ok()
}

fn location(path: &Path) -> Result<Option<(Anchor, Vec<u8>)>, Error> {
    let filename = path
        .file_name()
        .ok_or(Error::Protocol("invalid credential-store filename"))?;
    let name = native_bytes(filename)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match Anchor::open(parent, Root::Worktree) {
        Ok(anchor) => Ok(Some((anchor, name))),
        Err(crate::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn read(anchor: &Anchor, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let Some(meta) = anchor.lstat(name)? else {
        return Ok(None);
    };
    if !matches!(meta.kind, Kind::File { .. }) {
        return Err(Error::Protocol("credential store is not a regular file"));
    }
    let (file, _) = anchor.open_read(name)?;
    let mut bytes = Vec::new();
    file.take(STORE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > STORE_LIMIT {
        return Err(Error::Protocol("credential store exceeds size limit"));
    }
    Ok(Some(bytes))
}

fn rewrite(
    anchor: &Anchor,
    name: &[u8],
    pattern: &Credential,
    insert: Option<&Credential>,
) -> Result<(), Error> {
    let mut lock = LockFile::acquire_at(anchor, name, crate::fsx::FsyncComponent::Reference)?;
    let before = anchor.lstat(name)?;
    let existing = read(anchor, name)?.unwrap_or_default();
    let mut next = insert.map(Credential::url).transpose()?.unwrap_or_default();
    for line in existing.split_inclusive(|&byte| byte == b'\n') {
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        if !parse_url(content).is_some_and(|credential| pattern.matches(&credential)) {
            next.extend_from_slice(content);
            next.push(b'\n');
        }
    }
    if next.len() > STORE_LIMIT {
        return Err(Error::Protocol("credential store exceeds size limit"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    lock.write_all(&next)?;
    lock.sync_content()?;
    if anchor.lstat(name)? != before {
        return Err(Error::Protocol("credential store changed during update"));
    }
    lock.publish_synced()?;
    Ok(())
}
