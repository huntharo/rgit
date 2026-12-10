//! Bounded Git credential helper protocol. The caller supplies process I/O.
#[cfg(unix)]
pub mod cache;
pub(super) mod plumbing;

use std::io;

use ureq::http::Uri;

use super::{Error, HttpCredential};
use crate::store::config_stack::Setting;

pub const CREDENTIAL_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub enum CredentialOperation {
    Get,
    Store,
    Erase,
}

impl CredentialOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Store => "store",
            Self::Erase => "erase",
        }
    }
}

pub trait CredentialRunner: Send + Sync {
    fn run(
        &self,
        helper: &[u8],
        operation: CredentialOperation,
        input: &[u8],
    ) -> io::Result<Option<Vec<u8>>>;
}

pub(super) struct Exchange {
    helpers: Vec<Vec<u8>>,
    protocol: String,
    host: String,
    path: Option<String>,
    username: Option<String>,
    password: Option<String>,
    quit: bool,
}

impl Exchange {
    pub fn new(uri: &Uri, settings: &[Setting]) -> Result<Option<Self>, Error> {
        let mut exchange = Self {
            helpers: Vec::new(),
            protocol: uri
                .scheme_str()
                .ok_or(Error::Protocol("missing credential protocol"))?
                .to_owned(),
            host: uri
                .authority()
                .ok_or(Error::Protocol("missing credential host"))?
                .to_string(),
            path: Some(decode(uri.path().trim_start_matches('/'))?),
            username: None,
            password: None,
            quit: false,
        };
        exchange.configure(settings)?;
        if exchange.helpers.is_empty() {
            return Ok(None);
        }
        exchange.input()?;
        Ok(Some(exchange))
    }

    fn configure(&mut self, settings: &[Setting]) -> Result<(), Error> {
        let mut use_path = false;
        let explicit_username = self.username.is_some();
        let mut username_rank = 0;
        let mut path_rank = 0;
        for setting in settings {
            let entry = &setting.entry;
            if entry.section.as_ref() != b"credential" {
                continue;
            }
            let rank = if let Some(url) = entry.subsection.as_deref() {
                let Some(rank) = self.match_url(url)? else {
                    continue;
                };
                rank
            } else {
                0
            };
            match entry.name.as_slice() {
                b"helper" => {
                    let value = entry
                        .value
                        .as_deref()
                        .ok_or(Error::Protocol("missing credential helper value"))?;
                    if value.is_empty() {
                        self.helpers.clear();
                    } else {
                        self.helpers.push(value.to_vec());
                    }
                }
                b"username" if !explicit_username && rank >= username_rank => {
                    let value = entry
                        .value
                        .as_deref()
                        .ok_or(Error::Protocol("missing credential username"))?;
                    self.username = Some(field(value)?.to_owned());
                    username_rank = rank;
                }
                b"usehttppath" if rank >= path_rank => {
                    use_path = crate::store::config::boolean(entry)?;
                    path_rank = rank;
                }
                _ => {}
            }
        }
        if !use_path && matches!(self.protocol.as_str(), "http" | "https") {
            self.path = None;
        }
        Ok(())
    }

    fn match_url(&self, value: &[u8]) -> Result<Option<usize>, Error> {
        let Ok(url) = std::str::from_utf8(value) else {
            return Ok(None);
        };
        let Some((scheme, rest)) = url.split_once("://") else {
            return Ok(None);
        };
        if !scheme.eq_ignore_ascii_case(&self.protocol) {
            return Ok(None);
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (username, host) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(user, host)| (Some(user), host));
        if let Some(username) = username
            && Some(decode(username)?.as_str()) != self.username.as_deref()
        {
            return Ok(None);
        }
        let host_match = host.eq_ignore_ascii_case(&self.host)
            || host.strip_prefix("*.").is_some_and(|suffix| {
                self.host
                    .split_once('.')
                    .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(suffix))
            });
        if !host_match {
            return Ok(None);
        }
        let path = decode(path.trim_end_matches('/'))?;
        let actual = self.path.as_deref().unwrap_or_default();
        if !path.is_empty()
            && actual != path
            && !actual
                .strip_prefix(&path)
                .is_some_and(|tail| tail.starts_with('/'))
        {
            return Ok(None);
        }
        Ok(Some(1 + path.len() * 2 + usize::from(username.is_some())))
    }

    fn input(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        for (key, value) in [
            ("protocol", Some(self.protocol.as_str())),
            ("host", Some(self.host.as_str())),
            ("path", self.path.as_deref()),
            ("username", self.username.as_deref()),
            ("password", self.password.as_deref()),
        ] {
            if let Some(value) = value {
                field(value.as_bytes())?;
                if out.len() + key.len() + value.len() + 3 > CREDENTIAL_LIMIT {
                    return Err(Error::Protocol("credential request too large"));
                }
                out.extend_from_slice(key.as_bytes());
                out.push(b'=');
                out.extend_from_slice(value.as_bytes());
                out.push(b'\n');
            }
        }
        out.push(b'\n');
        Ok(out)
    }

    pub(super) fn get(
        &mut self,
        runner: &dyn CredentialRunner,
    ) -> Result<Option<HttpCredential>, Error> {
        if !self.fill(runner)? {
            return Ok(None);
        }
        Ok(self
            .username
            .as_ref()
            .zip(self.password.as_ref())
            .map(|(username, password)| HttpCredential::Basic {
                username: username.clone(),
                password: password.clone(),
            }))
    }

    fn fill(&mut self, runner: &dyn CredentialRunner) -> Result<bool, Error> {
        if self.username.is_some() && self.password.is_some() {
            return Ok(true);
        }
        for i in 0..self.helpers.len() {
            let Some(output) =
                runner.run(&self.helpers[i], CredentialOperation::Get, &self.input()?)?
            else {
                continue;
            };
            for (key, value) in fields(&output)? {
                match key {
                    b"username" => self.username = Some(value.to_owned()),
                    b"password" => self.password = Some(value.to_owned()),
                    b"quit" => self.quit = matches!(value, "1" | "true" | "yes" | "on"),
                    b"protocol" if value != self.protocol => {
                        return Err(Error::Protocol("helper changed credential protocol"));
                    }
                    b"host" if value != self.host => {
                        return Err(Error::Protocol("helper changed credential host"));
                    }
                    b"path" if Some(value) != self.path.as_deref() => {
                        return Err(Error::Protocol("helper changed credential path"));
                    }
                    b"url" => return Err(Error::Protocol("helper changed credential URL")),
                    _ => {}
                }
            }
            if self.username.is_some() && self.password.is_some() {
                return Ok(true);
            }
            if self.quit {
                return Err(Error::Protocol("credential helper refused to continue"));
            }
        }
        Ok(false)
    }

    pub(super) fn notify(
        &self,
        runner: &dyn CredentialRunner,
        op: CredentialOperation,
    ) -> Result<(), Error> {
        let input = self.input()?;
        for helper in &self.helpers {
            runner.run(helper, op, &input)?;
        }
        Ok(())
    }
}

pub(super) fn configured(settings: &[Setting]) -> bool {
    settings.iter().any(|setting| {
        setting.entry.section.as_ref() == b"credential" && setting.entry.name == b"helper"
    })
}

fn fields(input: &[u8]) -> Result<Vec<(&[u8], &str)>, Error> {
    if input.len() > CREDENTIAL_LIMIT {
        return Err(Error::Protocol("credential response too large"));
    }
    let mut fields = Vec::new();
    let mut lines = input.split_inclusive(|&b| b == b'\n');
    while let Some(raw) = lines.next() {
        let line = raw
            .strip_suffix(b"\n")
            .ok_or(Error::Protocol("unterminated credential line"))?;
        if line.is_empty() {
            if lines.next().is_some() {
                return Err(Error::Protocol("data after credential terminator"));
            }
            break;
        }
        let index = line
            .iter()
            .position(|&b| b == b'=')
            .ok_or(Error::Protocol("malformed credential field"))?;
        let key = &line[..index];
        if key.is_empty()
            || !key
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"![]_-".contains(b))
        {
            return Err(Error::Protocol("invalid credential field name"));
        }
        fields.push((key, field(&line[index + 1..])?));
    }
    Ok(fields)
}

fn field(bytes: &[u8]) -> Result<&str, Error> {
    if bytes.iter().any(u8::is_ascii_control) {
        return Err(Error::Protocol("control byte in credential field"));
    }
    std::str::from_utf8(bytes).map_err(|_| Error::Protocol("invalid credential field encoding"))
}

fn decode(input: &str) -> Result<String, Error> {
    let mut out = Vec::new();
    let mut input = input.as_bytes().iter().copied();
    while let Some(b) = input.next() {
        if b == b'%' {
            let mut hex = || {
                input
                    .next()
                    .and_then(|b| char::from(b).to_digit(16))
                    .map(|n| n as u8)
            };
            let high = hex().ok_or(Error::Protocol("invalid credential URL escape"))?;
            let low = hex().ok_or(Error::Protocol("invalid credential URL escape"))?;
            out.push((high << 4) | low);
        } else {
            out.push(b);
        }
    }
    Ok(field(&out)?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credential_framing_excludes_every_control_byte() {
        for key in [
            b"protocol".as_slice(),
            b"host",
            b"path",
            b"username",
            b"password",
            b"capability[]",
        ] {
            for b in 0..=127u8 {
                if b.is_ascii_control() {
                    let record = [key, b"=left", &[b], b"right\n\n"].concat();
                    assert!(fields(&record).is_err(), "{key:?} {b}");
                }
            }
        }
        for malformed in [
            b"no-equals\n".as_slice(),
            b"username=a",
            b"\npassword=x\n",
            b"=value\n",
        ] {
            assert!(fields(malformed).is_err());
        }
        assert!(fields(b"username=alice\npassword=a=b\n\n").is_ok());
        assert!(fields(b"").is_ok());
    }
}
