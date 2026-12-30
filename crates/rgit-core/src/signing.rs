//! Git signatures over the original object bytes.

#[cfg(any(unix, test))]
mod agent;
pub mod gpg;

use std::{
    borrow::Cow,
    fmt,
    io::Read,
    path::{Path, PathBuf},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use puressh::{
    format::Reader,
    hostkey::{HostKey, host_key_verify_by_name},
    key::PrivateKey,
};
use rgit_kernel::{
    oid::HashKind,
    sshsig::{self, Envelope, Hash},
};
use sha2::{Digest, Sha256, Sha512};

use crate::{
    BStr, Error, ObjectKind, Repository,
    fsx::{Anchor, Root},
    log_show::{Commit, Person},
};

/// Explicit requests override repository-local signing defaults.
#[derive(Clone, Copy, Default)]
pub enum Signing<'a> {
    #[default]
    Config,
    Off,
    On,
    Key(&'a [u8]),
    Ssh(Option<&'a [u8]>),
    External {
        format: gpg::Format,
        key: Option<&'a [u8]>,
        runner: &'a dyn gpg::Runner,
    },
}

#[derive(Debug)]
enum Failure {
    Input(&'static str),
    Codec(sshsig::Error),
    Ssh(puressh::Error),
    #[cfg(any(unix, test))]
    Agent(&'static str, puressh::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(message) => f.write_str(message),
            Self::Codec(error) => write!(f, "invalid SSH signature: {error:?}"),
            #[cfg(any(unix, test))]
            Self::Agent(context, error) => write!(f, "{context}: {error}"),
            Self::Ssh(error) => write!(f, "SSH signing or verification failed: {error}"),
        }
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ssh(error) => Some(error),
            #[cfg(any(unix, test))]
            Self::Agent(_, error) => Some(error),
            Self::Input(_) | Self::Codec(_) => None,
        }
    }
}

impl From<Failure> for Error {
    fn from(value: Failure) -> Self {
        Self::Other(Box::new(value))
    }
}

impl From<sshsig::Error> for Error {
    fn from(value: sshsig::Error) -> Self {
        Failure::Codec(value).into()
    }
}

fn input(message: &'static str) -> Error {
    Failure::Input(message).into()
}

pub(crate) enum Signer<'a> {
    Ssh(Box<dyn HostKey + Send>),
    #[cfg(unix)]
    Agent(agent::Agent),
    External {
        format: gpg::Format,
        key: Option<&'a [u8]>,
        runner: &'a dyn gpg::Runner,
    },
}

impl<'a> Signer<'a> {
    pub(crate) fn new(
        repo: &crate::store::Repository,
        signing: Signing<'a>,
        config_default: bool,
    ) -> Result<Option<Self>, Error> {
        let explicit_key = match signing {
            Signing::Off => return Ok(None),
            Signing::Config if !config_default => return Ok(None),
            Signing::Key(key) => Some(key),
            Signing::Ssh(key) => key,
            Signing::External {
                format,
                key,
                runner,
            } => {
                return Ok(Some(Self::External {
                    format,
                    key,
                    runner,
                }));
            }
            Signing::Config | Signing::On => None,
        };
        if !matches!(signing, Signing::Ssh(_))
            && !value(repo, b"gpg", None, b"format")
                .is_some_and(|format| format.eq_ignore_ascii_case(b"ssh"))
        {
            return Err(Error::UnsupportedCapability(
                "signing requires gpg.format=ssh",
            ));
        }
        let key = explicit_key
            .or_else(|| value(repo, b"user", None, b"signingkey"))
            .filter(|key| !key.is_empty())
            .ok_or_else(|| input("SSH signing requires user.signingKey or an explicit key"))?;
        if value(repo, b"gpg", Some(b"ssh"), b"program").is_some()
            || [b"ssh-".as_slice(), b"ecdsa-", b"sk-"]
                .iter()
                .any(|prefix| key.starts_with(prefix) && key.contains(&b' '))
        {
            return Err(Error::UnsupportedCapability(
                "external SSH signing programs and bare literal SSH public keys; use an OpenSSH private key path or key:: with an SSH agent",
            ));
        }
        if let Some(literal) = key.strip_prefix(b"key::") {
            return Self::from_agent(public_line(literal)?, false).map(Some);
        }
        let bytes = credential(repo, key, 128 * 1024)?;
        if !bytes.starts_with(PEM_BEGIN.as_bytes()) {
            return Self::from_agent(public_line(&bytes)?, false).map(Some);
        }
        let pem =
            std::str::from_utf8(&bytes).map_err(|_| input("invalid OpenSSH private key text"))?;
        if let Some(public) = encrypted_public_key(pem)? {
            return Self::from_agent(public, true).map(Some);
        }
        let key = PrivateKey::parse_openssh_pem(pem, None).map_err(Failure::Ssh)?;
        let key = key.into_host_key().map_err(Failure::Ssh)?;
        signature_algorithm(key.algorithm().as_bytes())?;
        Ok(Some(Self::Ssh(key)))
    }

    #[cfg(unix)]
    fn from_agent(key: Vec<u8>, encrypted: bool) -> Result<Self, Error> {
        agent::Agent::connect(key, encrypted).map(Self::Agent)
    }

    #[cfg(not(unix))]
    fn from_agent(_: Vec<u8>, _: bool) -> Result<Self, Error> {
        Err(Error::UnsupportedCapability(
            "SSH agent signing requires Unix, use an unencrypted OpenSSH private key",
        ))
    }

    pub(crate) fn sign(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        match self {
            Self::Ssh(key) => ssh_signature(&key.public_blob(), data, |message| {
                key.sign(message).map_err(|e| Failure::Ssh(e).into())
            }),
            #[cfg(unix)]
            Self::Agent(agent) => agent.sign(data),
            Self::External {
                format,
                key,
                runner,
            } => gpg::signed(
                runner.run(*format, gpg::Operation::Sign { key: *key }, data)?,
                *format,
            ),
        }
    }

    pub(crate) fn sign_commit(&self, hash: HashKind, data: &mut Vec<u8>) -> Result<(), Error> {
        let armor = self.sign(data)?;
        let end = data
            .windows(2)
            .position(|slice| slice == b"\n\n")
            .ok_or_else(|| input("missing commit header separator"))?
            + 1;
        let mut header = commit_header(hash).to_vec();
        for (i, line) in armor.split_inclusive(|&byte| byte == b'\n').enumerate() {
            if i != 0 {
                header.push(b' ');
            }
            header.extend_from_slice(line);
        }
        data.splice(end..end, header);
        Ok(())
    }
}

fn ssh_signature(
    key: &[u8],
    data: &[u8],
    sign: impl FnOnce(&[u8]) -> Result<Vec<u8>, Error>,
) -> Result<Vec<u8>, Error> {
    let mut envelope = Envelope {
        key,
        reserved: b"",
        hash: Hash::Sha512,
        signature: b"",
    };
    let signature = sign(&envelope.signed_data(&Sha512::digest(data))?)?;
    envelope.signature = &signature;
    Ok(sshsig::armor(&envelope.encode()?)?)
}

fn verify_ssh(public: &[u8], message: &[u8], blob: &[u8]) -> Result<&'static str, Error> {
    let mut signature = blob;
    let (algorithm, key_algorithm, key_type) =
        signature_algorithm(sshsig::string(&mut signature)?)?;
    let mut key = public;
    if sshsig::string(&mut key)? != key_algorithm
        || sshsig::string(&mut signature)?.is_empty()
        || !signature.is_empty()
    {
        return Err(input("mismatched key algorithm or malformed SSH signature"));
    }
    let verifier = host_key_verify_by_name(algorithm, public).map_err(Failure::Ssh)?;
    verifier.verify(message, blob).map_err(Failure::Ssh)?;
    Ok(key_type)
}

fn commit_header(hash: HashKind) -> &'static [u8] {
    match hash {
        HashKind::Sha1 => b"gpgsig ",
        HashKind::Sha256 => b"gpgsig-sha256 ",
    }
}

fn signature_algorithm(name: &[u8]) -> Result<(&'static str, &'static [u8], &'static str), Error> {
    match name {
        b"ssh-ed25519" => Ok(("ssh-ed25519", b"ssh-ed25519", "ED25519")),
        b"ecdsa-sha2-nistp256" => Ok(("ecdsa-sha2-nistp256", b"ecdsa-sha2-nistp256", "ECDSA")),
        b"rsa-sha2-512" => Ok(("rsa-sha2-512", b"ssh-rsa", "RSA")),
        b"rsa-sha2-256" => Ok(("rsa-sha2-256", b"ssh-rsa", "RSA")),
        _ => Err(Error::UnsupportedCapability("SSH signature algorithm")),
    }
}

const PEM_BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";

/// OpenSSH PROTOCOL.key keeps the public blob outside the encrypted section.
/// Leave all parsing of unencrypted private material to the local signer.
fn encrypted_public_key(pem: &str) -> Result<Option<Vec<u8>>, Error> {
    let malformed = || input("invalid OpenSSH private key envelope");
    let body = pem
        .trim_end()
        .strip_prefix(PEM_BEGIN)
        .and_then(|body| body.strip_suffix("-----END OPENSSH PRIVATE KEY-----"))
        .ok_or_else(malformed)?;
    let encoded: String = body.split_ascii_whitespace().collect();
    let decoded = STANDARD.decode(encoded).map_err(|_| malformed())?;
    let mut header = Reader::new(
        decoded
            .strip_prefix(b"openssh-key-v1\0")
            .ok_or_else(malformed)?,
    );
    let cipher = header.read_string().map_err(Failure::Ssh)?;
    if cipher == b"none" {
        return Ok(None);
    }
    let kdf = header.read_string().map_err(Failure::Ssh)?;
    let options = header.read_string().map_err(Failure::Ssh)?;
    if cipher.is_empty()
        || kdf != b"bcrypt"
        || options.is_empty()
        || header.read_u32().map_err(Failure::Ssh)? != 1
    {
        return Err(malformed());
    }
    let key = header.read_string().map_err(Failure::Ssh)?;
    let ciphertext = header.read_string().map_err(Failure::Ssh)?;
    // Authenticated ciphers append the authentication tag outside the string.
    let tag_len = match cipher {
        b"aes128-gcm@openssh.com"
        | b"aes256-gcm@openssh.com"
        | b"chacha20-poly1305@openssh.com" => 16,
        _ => 0,
    };
    if ciphertext.is_empty() || header.remaining() != tag_len {
        return Err(malformed());
    }
    Ok(Some(key.to_vec()))
}

fn public_line(line: &[u8]) -> Result<Vec<u8>, Error> {
    let malformed = || input("expected one OpenSSH public key or an OpenSSH private key");
    let line = line.trim_ascii();
    if line.contains(&b'\n') || line.contains(&b'\r') {
        return Err(malformed());
    }
    let mut words = line
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty());
    public_blob(
        words.next().ok_or_else(malformed)?,
        words.next().ok_or_else(malformed)?,
    )
}

fn public_blob(algorithm: &[u8], encoded: &[u8]) -> Result<Vec<u8>, Error> {
    if !matches!(
        algorithm,
        b"ssh-ed25519" | b"ecdsa-sha2-nistp256" | b"ssh-rsa"
    ) {
        return Err(Error::UnsupportedCapability("SSH public key algorithm"));
    }
    if encoded.len() > 16 * 1024 {
        return Err(input("SSH public key exceeds size limit"));
    }
    let key = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .map_err(|_| input("invalid SSH public key base64"))?;
    if sshsig::string(&mut key.as_slice())? != algorithm {
        return Err(input("mismatched SSH public key algorithm"));
    }
    Ok(key)
}

fn native_path(value: &[u8]) -> Result<&Path, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Path::new(std::ffi::OsStr::from_bytes(value)))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(
            std::str::from_utf8(value).map_err(|_| input("invalid SSH path encoding"))?,
        ))
    }
}

fn credential(repo: &crate::store::Repository, value: &[u8], limit: u64) -> Result<Vec<u8>, Error> {
    let path = if let Some(relative) = value.strip_prefix(b"~/") {
        let home = crate::environment::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .ok_or_else(|| input("SSH path requires a home directory"))?;
        PathBuf::from(home).join(native_path(relative)?)
    } else {
        repo.work_dir()
            .unwrap_or(repo.git_dir())
            .join(native_path(value)?)
    };
    let parent = path
        .parent()
        .ok_or_else(|| input("missing SSH path parent"))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| input("missing SSH file name"))?;
    let anchor = Anchor::open(parent, Root::Worktree)?;
    let leaf = leaf.as_encoded_bytes();
    let (file, _) = anchor.open_read(leaf)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(input("SSH credential or trust file exceeds size limit"));
    }
    Ok(bytes)
}

pub struct Verified {
    pub format: Option<gpg::Format>,
    pub principal: String,
    pub key_type: &'static str,
    pub fingerprint: String,
    pub key_id: String,
    pub primary_fingerprint: String,
    pub trust: gpg::Trust,
}

pub struct SignedObject {
    pub id: crate::ObjectId,
    pub data: Vec<u8>,
    pub kind: ObjectKind,
}

/// The trust file is opened only when a signed object is encountered and is
/// reused for the lifetime of one verification or display command.
pub struct Verifier<'a> {
    repo: &'a Repository,
    signers: Option<Vec<Allowed>>,
    gpg: Option<&'a dyn gpg::Runner>,
    minimum_trust: gpg::Trust,
    diagnostics: Vec<u8>,
}

impl<'a> Verifier<'a> {
    pub fn new(repo: &'a Repository) -> Self {
        Self {
            repo,
            signers: None,
            gpg: None,
            minimum_trust: gpg::Trust::default(),
            diagnostics: Vec::new(),
        }
    }

    pub fn with_gpg(mut self, runner: &'a dyn gpg::Runner, minimum_trust: gpg::Trust) -> Self {
        self.gpg = Some(runner);
        self.minimum_trust = minimum_trust;
        self
    }

    /// Human verifier diagnostics, excluding the machine-readable status
    /// records multiplexed onto the same descriptor by the launcher.
    pub fn gpg_diagnostics(&self) -> Vec<u8> {
        self.diagnostics
            .split_inclusive(|&byte| byte == b'\n')
            .filter(|line| !line.starts_with(b"[GNUPG:] "))
            .flatten()
            .copied()
            .collect()
    }

    pub fn raw_gpg_records(&self) -> impl Iterator<Item = &[u8]> {
        gpg::records(&self.diagnostics)
    }

    pub fn read(&self, name: &BStr, expected: ObjectKind) -> Result<SignedObject, Error> {
        let id = self.repo.resolve(name)?;
        let object = self.repo.inner.object_database()?.read(id.oid())?;
        let kind = ObjectKind::from(object.kind);
        if kind != expected {
            return Err(Error::UnexpectedKind {
                expected,
                actual: kind,
            });
        }
        Ok(SignedObject {
            id,
            data: object.data,
            kind,
        })
    }

    /// Bytes presented to the verifier, suitable for verbose output.
    pub fn payload<'data>(
        &self,
        kind: ObjectKind,
        data: &'data [u8],
    ) -> Result<Cow<'data, [u8]>, Error> {
        Ok(match kind {
            ObjectKind::Commit => commit_signature(self.repo.object_hash(), data)?
                .map_or(Cow::Borrowed(data), |(payload, _)| Cow::Owned(payload)),
            ObjectKind::Tag => {
                Cow::Borrowed(tag_signature(data).map_or(data, |(payload, _)| payload))
            }
            ObjectKind::Tree | ObjectKind::Blob => Cow::Borrowed(data),
        })
    }

    pub fn verify(&mut self, kind: ObjectKind, data: &[u8]) -> Result<Option<Verified>, Error> {
        self.diagnostics.clear();
        let (payload, armor) = match kind {
            ObjectKind::Commit => {
                let hash = self.repo.object_hash();
                let Some((payload, armor)) = commit_signature(hash, data)? else {
                    return Ok(None);
                };
                (Cow::Owned(payload), Cow::Owned(armor))
            }
            ObjectKind::Tag => {
                let Some((payload, armor)) = tag_signature(data) else {
                    return Ok(None);
                };
                (Cow::Borrowed(payload), Cow::Borrowed(armor))
            }
            ObjectKind::Blob | ObjectKind::Tree => return Ok(None),
        };
        if let Some(format) = gpg::kind(&armor) {
            let runner = self
                .gpg
                .ok_or(Error::UnsupportedCapability("external signature verifier"))?;
            let output = runner.run(format, gpg::Operation::Verify { armor: &armor }, &payload)?;
            self.diagnostics = output.stderr;
            let result = gpg::verified(&self.diagnostics, self.minimum_trust)?;
            if !output.success {
                return Err(input("GnuPG verification process failed"));
            }
            return Ok(Some(Verified {
                format: Some(format),
                principal: String::from_utf8_lossy(result.principal).into_owned(),
                key_type: format.name(),
                fingerprint: String::from_utf8_lossy(result.fingerprint).into_owned(),
                primary_fingerprint: String::from_utf8_lossy(result.primary).into_owned(),
                key_id: String::from_utf8_lossy(result.key).into_owned(),
                trust: result.trust,
            }));
        }
        let time = match kind {
            ObjectKind::Commit => {
                Commit::parse(&payload, self.repo.object_hash())?
                    .committer
                    .seconds
            }
            ObjectKind::Tag => {
                let (headers, _) = crate::log_show::split_message(&payload)?;
                let mut taggers = headers
                    .split(|&byte| byte == b'\n')
                    .filter_map(|line| line.strip_prefix(b"tagger "));
                let tagger = taggers
                    .next()
                    .filter(|_| taggers.next().is_none())
                    .ok_or_else(|| input("missing or duplicate signed tagger"))?;
                Person::parse(tagger)?.seconds
            }
            ObjectKind::Blob | ObjectKind::Tree => return Ok(None),
        };
        let wire = sshsig::unarmor(&armor)?;
        let envelope = sshsig::decode(&wire)?;
        let digest = match envelope.hash {
            Hash::Sha256 => Sha256::digest(&payload).to_vec(),
            Hash::Sha512 => Sha512::digest(&payload).to_vec(),
        };
        let key_type = verify_ssh(
            envelope.key,
            &envelope.signed_data(&digest)?,
            envelope.signature,
        )?;
        if self.signers.is_none() {
            self.signers = Some(load_allowed(self.repo)?);
        }
        let signer = self
            .signers
            .iter()
            .flatten()
            .find(|entry| entry.key == envelope.key && entry.permits(time))
            .ok_or_else(|| input("SSH key is not allowed for Git at the object timestamp"))?;
        let fingerprint = STANDARD_NO_PAD.encode(Sha256::digest(envelope.key));
        Ok(Some(Verified {
            format: None,
            principal: signer.principal.clone(),
            key_type,
            key_id: format!("SHA256:{fingerprint}"),
            fingerprint,
            primary_fingerprint: String::new(),
            trust: gpg::Trust::Fully,
        }))
    }
}

/// Return the original tag message and the trailing signature, if present.
pub fn tag_signature(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = data.windows(2).position(|line| line == b"\n\n")? + 2;
    let mut offset = separator;
    let mut signature = None;
    for line in data[separator..].split_inclusive(|&byte| byte == b'\n') {
        if line.strip_suffix(b"\n").unwrap_or(line) == sshsig::ARMOR_BEGIN
            || gpg::kind(line).is_some()
        {
            signature = Some(offset);
        }
        offset += line.len();
    }
    signature.map(|offset| data.split_at(offset))
}

type CommitSignature = (Vec<u8>, Vec<u8>);

fn commit_signature(hash: HashKind, data: &[u8]) -> Result<Option<CommitSignature>, Error> {
    let (headers, message) = crate::log_show::split_message(data)?;
    let wanted = commit_header(hash);
    let headers = headers.strip_suffix(b"\n").unwrap_or(headers);
    let lines = headers.split(|&byte| byte == b'\n');
    if !lines.clone().any(|line| line.starts_with(wanted)) {
        return Ok(None);
    }
    let mut payload = Vec::with_capacity(data.len());
    let mut armor = Vec::new();
    let mut in_signature = false;
    for line in lines {
        let signature = if let Some(first) = line.strip_prefix(wanted) {
            if !armor.is_empty() {
                return Err(input("duplicate commit signature header"));
            }
            in_signature = true;
            Some(first)
        } else if in_signature && line.starts_with(b" ") {
            Some(&line[1..])
        } else {
            in_signature = false;
            None
        };
        if let Some(line) = signature {
            if armor.len().saturating_add(line.len()) >= gpg::OUTPUT_LIMIT {
                return Err(input("signature armor exceeds size limit"));
            }
            armor.extend_from_slice(line);
            armor.push(b'\n');
        } else {
            payload.extend_from_slice(line);
            payload.push(b'\n');
        }
    }
    payload.push(b'\n');
    payload.extend_from_slice(message);
    Ok(Some((payload, armor)))
}

struct Allowed {
    key: Vec<u8>,
    principal: String,
    namespace: bool,
    after: Option<i64>,
    before: Option<i64>,
}

impl Allowed {
    fn permits(&self, time: i64) -> bool {
        self.namespace
            && self.after.is_none_or(|after| time >= after)
            && self.before.is_none_or(|before| time <= before)
    }
}

fn value<'a>(
    repo: &'a crate::store::Repository,
    section: &[u8],
    subsection: Option<&[u8]>,
    name: &[u8],
) -> Option<&'a [u8]> {
    repo.worktree_config()
        .into_iter()
        .chain(Some(repo.config()))
        .find_map(|config| config.get(section, subsection, name))
        .map(|entry| entry.value.as_deref().unwrap_or_default())
}

fn load_allowed(repo: &Repository) -> Result<Vec<Allowed>, Error> {
    let config = |name| value(&repo.inner, b"gpg", Some(b"ssh"), name);
    if config(b"revocationfile").is_some() {
        return Err(Error::UnsupportedCapability("gpg.ssh.revocationFile"));
    }
    let file = config(b"allowedsignersfile")
        .filter(|path| !path.is_empty())
        .ok_or_else(|| input("SSH verification requires gpg.ssh.allowedSignersFile"))?;
    let bytes = credential(&repo.inner, file, 4 * 1024 * 1024)?;
    let content = std::str::from_utf8(&bytes).map_err(|_| input("invalid allowed signers text"))?;
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(allowed_line)
        .collect()
}

fn allowed_line(line: &str) -> Result<Allowed, Error> {
    let malformed = || input("malformed allowed signers entry");
    let (principals, rest) = line.split_once([' ', '\t']).ok_or_else(malformed)?;
    if principals
        .split(',')
        .any(|p| p.is_empty() || p.chars().any(char::is_control))
    {
        return Err(malformed());
    }
    let mut allowed = Allowed {
        key: Vec::new(),
        principal: principals
            .split(',')
            .next()
            .ok_or_else(malformed)?
            .to_owned(),
        namespace: true,
        after: None,
        before: None,
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let delim = rest.find([' ', '\t']).ok_or_else(malformed)?;
    let first = &rest[..delim];
    let keys = if matches!(first, "ssh-ed25519" | "ecdsa-sha2-nistp256" | "ssh-rsa") {
        rest
    } else {
        // An option's commas are separators only outside its quoted value.
        let mut rest = rest;
        let mut saw_namespace = false;
        loop {
            let (name, value) = rest.split_once("=\"").ok_or_else(malformed)?;
            let (value, tail) = value.split_once('"').ok_or_else(malformed)?;
            if name.eq_ignore_ascii_case("namespaces") && !saw_namespace {
                allowed.namespace = namespace_matches(value)?;
                saw_namespace = true;
            } else if name.eq_ignore_ascii_case("valid-after") && allowed.after.is_none() {
                allowed.after = Some(validity(value)?);
            } else if name.eq_ignore_ascii_case("valid-before") && allowed.before.is_none() {
                allowed.before = Some(validity(value)?);
            } else {
                return Err(input("unsupported or duplicate allowed signers option"));
            }
            if let Some(next) = tail.strip_prefix(',') {
                rest = next;
            } else if tail.starts_with([' ', '\t']) {
                break tail;
            } else {
                return Err(malformed());
            }
        }
    };
    if allowed
        .after
        .zip(allowed.before)
        .is_some_and(|(after, before)| after >= before)
    {
        return Err(input("invalid allowed signers validity window"));
    }
    let mut words = keys.split_ascii_whitespace();
    let algorithm = words.next().ok_or_else(malformed)?;
    let encoded = words.next().ok_or_else(malformed)?;
    allowed.key = public_blob(algorithm.as_bytes(), encoded.as_bytes())?;
    Ok(allowed)
}

fn namespace_matches(value: &str) -> Result<bool, Error> {
    let mut admitted = false;
    for part in value.split(',') {
        let (pattern, negated) = part.strip_prefix('!').map_or((part, false), |p| (p, true));
        if pattern.is_empty() || !pattern.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(input("invalid allowed signers namespace pattern"));
        }
        // The fixed three-byte target keeps the glob evaluation bounded.
        let mut matches = [true, false, false, false];
        for byte in pattern.bytes() {
            if byte == b'*' {
                for index in 1..4 {
                    matches[index] |= matches[index - 1];
                }
            } else {
                for (index, target) in b"git".iter().enumerate().rev() {
                    matches[index + 1] = matches[index] && (byte == b'?' || byte == *target);
                }
                matches[0] = false;
            }
        }
        if matches[3] && negated {
            return Ok(false);
        }
        admitted |= matches[3];
    }
    Ok(admitted)
}

fn validity(value: &str) -> Result<i64, Error> {
    let value = if let Some(utc) = value.strip_suffix('Z') {
        utc
    } else if crate::environment::var_os("TZ")
        .is_some_and(|tz| tz == "UTC" || tz == "UTC0" || tz == "Etc/UTC")
    {
        value
    } else {
        return Err(Error::UnsupportedCapability(
            "allowed signers local time; use a UTC Z suffix",
        ));
    };
    let malformed = || input("invalid allowed signers timestamp");
    if !matches!(value.len(), 8 | 12 | 14) || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed());
    }
    let parse = |from, to| {
        value
            .get(from..to)
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| malformed())
    };
    let (year, month, day) = (parse(0, 4)?, parse(4, 6)?, parse(6, 8)?);
    let (hour, minute, second) = (parse(8, 10)?, parse(10, 12)?, parse(12, 14)?);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return Err(malformed()),
    };
    if year == 0 || !(1..=month_days).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return Err(malformed());
    }
    let year = year - i64::from(month < 3);
    let era = year.div_euclid(400);
    let y = year.rem_euclid(400);
    let m = if month < 3 { month + 9 } else { month - 3 };
    let days = era * 146_097 + y * 365 + y / 4 - y / 100 + (153 * m + 2) / 5 + day - 1 - 719_468;
    Ok(days * 86_400 + hour * 3_600 + minute * 60 + second)
}
