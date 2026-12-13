//! SSH agent signing (RFC 9987 §§5.5–5.6). Keep the exchange independent
//! of Unix sockets so the same framing and validation run in tests everywhere.

use std::io::{Read, Write};

use puressh::{
    Error::{Format, Protocol},
    Result,
    format::{Reader, Writer},
    key::PublicKey,
};

use super::{Error, Failure, ssh_signature, verify_ssh};

const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
const FAILURE: u8 = 5;
const RSA_SHA2_512: u32 = 4;
const MAX_REPLY: usize = 256 * 1024;

#[cfg(unix)]
pub(crate) struct Agent {
    key: Vec<u8>,
    socket: std::os::unix::net::UnixStream,
    flags: u32,
}

#[cfg(unix)]
impl Agent {
    pub(super) fn connect(key: Vec<u8>, encrypted: bool) -> std::result::Result<Self, Error> {
        use std::{os::unix::net::UnixStream, time::Duration};

        let flags = signing_flags(&key).map_err(Failure::Ssh)?;
        let context = if encrypted {
            "encrypted OpenSSH key requires ssh-agent (check SSH_AUTH_SOCK and load the private key with ssh-add)"
        } else {
            "SSH public key requires ssh-agent (check SSH_AUTH_SOCK and load the private key with ssh-add)"
        };
        let failure = |error| Failure::Agent(context, error);
        let path = crate::environment::var_os("SSH_AUTH_SOCK")
            .filter(|path| !path.is_empty())
            .ok_or_else(|| failure(puressh::Error::Config("SSH_AUTH_SOCK is unset")))?;
        let socket = UnixStream::connect(path).map_err(|e| failure(e.into()))?;
        // Leave time for a confirmation prompt on constrained keys.
        let timeout = Some(Duration::from_secs(60));
        socket
            .set_read_timeout(timeout)
            .map_err(|e| failure(e.into()))?;
        socket
            .set_write_timeout(timeout)
            .map_err(|e| failure(e.into()))?;
        require_identity(&socket, &key).map_err(failure)?;
        Ok(Self { key, socket, flags })
    }

    pub(super) fn sign(&self, data: &[u8]) -> std::result::Result<Vec<u8>, Error> {
        sign(&self.socket, &self.key, data, self.flags)
    }
}

fn sign(
    stream: impl Read + Write,
    key: &[u8],
    data: &[u8],
    flags: u32,
) -> std::result::Result<Vec<u8>, Error> {
    ssh_signature(key, data, |message| {
        let signature = request_signature(stream, key, message, flags)
            .map_err(|error| Failure::Agent("ssh-agent signing failed", error))?;
        // Only publish a signature for this exact key and Git-domain message.
        verify_ssh(key, message, &signature)?;
        Ok(signature)
    })
}

fn signing_flags(key: &[u8]) -> Result<u32> {
    if key.len() > 16 * 1024 {
        return Err(Format("SSH public key exceeds size limit"));
    }
    match PublicKey::parse_wire_blob(key)?.algorithm() {
        "ssh-ed25519" | "ecdsa-sha2-nistp256" => Ok(0),
        "ssh-rsa" => Ok(RSA_SHA2_512),
        _ => Err(puressh::Error::Unsupported("SSH signing key algorithm")),
    }
}

fn exchange(mut stream: impl Read + Write, request: &[u8], expected: u8) -> Result<Vec<u8>> {
    stream.write_all(&(request.len() as u32).to_be_bytes())?;
    stream.write_all(request)?;
    stream.flush()?;
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if !(1..=MAX_REPLY).contains(&size) {
        return Err(Format("invalid agent reply length"));
    }
    let mut reply = vec![0; size];
    stream.read_exact(&mut reply)?;
    match reply[0] {
        FAILURE => Err(Protocol("agent refused request")),
        kind if kind == expected => Ok(reply),
        _ => Err(Protocol("unexpected agent reply")),
    }
}

fn require_identity(stream: impl Read + Write, key: &[u8]) -> Result<()> {
    let reply = exchange(stream, &[REQUEST_IDENTITIES], IDENTITIES_ANSWER)?;
    let mut body = Reader::new(&reply[1..]);
    let count = body.read_u32()?;
    let mut found = false;
    for _ in 0..count {
        found |= body.read_string()? == key;
        body.read_string()?; // comment
    }
    if !body.is_empty() {
        return Err(Format("trailing agent identity data"));
    }
    if !found {
        return Err(Protocol("configured signing key is not loaded"));
    }
    Ok(())
}

fn request_signature(
    stream: impl Read + Write,
    key: &[u8],
    message: &[u8],
    flags: u32,
) -> Result<Vec<u8>> {
    let mut request = Writer::new();
    request.write_u8(SIGN_REQUEST);
    request.write_string(key);
    request.write_string(message);
    request.write_u32(flags);
    let reply = exchange(stream, request.as_slice(), SIGN_RESPONSE)?;
    let mut body = Reader::new(&reply[1..]);
    let signature = body.read_string()?;
    if !body.is_empty() || signature.is_empty() {
        return Err(Format("malformed agent signature response"));
    }
    Ok(signature.to_vec())
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use rgit_kernel::sshsig;
    use sha2::{Digest, Sha512};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    // ssh-keygen -Y sign -n git over b"agent fixture\n" with a disposable key.
    const OPENSSH: &[u8] = b"-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgMH1qtbf3smWyPhKrS6LV4G7H1w
CjvQAt+sdTyf0kqhYAAAADZ2l0AAAAAAAAAAZzaGE1MTIAAABTAAAAC3NzaC1lZDI1NTE5
AAAAQNGR45IJJ5/DRL1tkhrzdZpDj8XqoTvILoiZ2uQY3/YR/H7kFbKIrmu2HlLNek/Q2H
/z+ooxqXmIbjy5Gt4fZQw=
-----END SSH SIGNATURE-----
";

    #[derive(Default)]
    struct Mock<'a> {
        replies: &'a [u8],
        requests: Vec<u8>,
    }

    impl Read for Mock<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len().min(3);
            self.replies.read(&mut buf[..len])
        }
    }

    impl Write for Mock<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.requests.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn frame(bytes: &[u8]) -> Vec<u8> {
        [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat()
    }

    #[test]
    fn agent_exchange_matches_openssh_and_rejects_every_truncation() -> TestResult {
        let wire = sshsig::unarmor(OPENSSH).map_err(crate::Error::from)?;
        let envelope = sshsig::decode(&wire).map_err(crate::Error::from)?;
        let key = envelope.key;
        let flags = signing_flags(key)?;
        assert_eq!(flags, 0);
        let identities = frame(
            &[
                &[12, 0, 0, 0, 2][..],
                &frame(b"other"),
                &frame(key),
                &frame(key),
                &frame(b"comment"),
            ]
            .concat(),
        );
        let signed = frame(&[&[14][..], &frame(envelope.signature)].concat());
        let replies = [identities.as_slice(), &signed].concat();
        for end in 0..=replies.len() {
            let mut stream = Mock {
                replies: &replies[..end],
                ..Mock::default()
            };
            let result = require_identity(&mut stream, key);
            assert_eq!(stream.requests, [0, 0, 0, 1, 11]);
            if end < identities.len() {
                assert!(result.is_err());
                continue;
            }
            result?;
            let data = b"agent fixture\n";
            let armor = sign(&mut stream, key, data, flags);
            if end == replies.len() {
                assert_eq!(armor?, OPENSSH);
                let message = envelope
                    .signed_data(&Sha512::digest(data))
                    .map_err(Error::from)?;
                let request = frame(&[&[13][..], &frame(key), &frame(&message), &[0; 4]].concat());
                assert_eq!(stream.requests[5..], request);
            } else {
                assert!(armor.is_err());
            }
        }
        let replay = Mock {
            replies: &signed,
            ..Mock::default()
        };
        assert!(sign(replay, key, b"other payload", flags).is_err());
        Ok(())
    }

    #[test]
    fn rsa_requests_sha512_and_verifies_sha256_responses() -> TestResult {
        // OpenSSH agent signature with SSH_AGENT_RSA_SHA2_256 over the same
        // Git-domain fixture, independently checked with ssh-keygen -Y verify.
        const RSA256: &[u8] = b"-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAARcAAAAHc3NoLXJzYQAAAAMBAAEAAAEBANIIpiu03JV6WG6EKta7/J
Etd8kzn60i7U0Orjylt7SxfITjkr/oVebslitJZR7KqatzTe2C6axFzXt3aS/twm0/IDUx
heP7BW0VxebOfLmlktOdR86gXYDHoknRBnfoSN8sEIPRxWH9VHsdkQ4GCOF3N3MBsJzoEJ
3M8/+7FsohZro1t8YdnvRPcxSOlfN7wVazZ2PO+A5mVFgwAIBncXqfp4XvDTjxHQkOM00h
jnfrC4EmBTKDZH6lr943YujLLJnP/4o1jqrtfqy+4S4B1EDBAeQOVxG7nGen/ROL2zyJuY
5GqUchEnjPrSKfXXzn6toH18JOglpdbCvvccCTuhcAAAADZ2l0AAAAAAAAAAZzaGE1MTIA
AAEUAAAADHJzYS1zaGEyLTI1NgAAAQCBwNCoq6zYiJ6Mewi01d4NFbM35tQMVX9iafQP4S
zXSpd0rS6VRXHVRzLmvhLpfuctBHCFkGNLTw+gb6LW2yzC2lBuAbqGrtZa/lsz3agQdEol
e7+0Ef99MkRFGQtPgdIyFPSDn5vh5D9mfMEdJkpiIQ6XZovBL9g2lFmVYqe5Xc2p75NZZ1
uex4NLlZJQoMJdCCK49qFoTV05+oEN/d1PSY96DeH4UV9beQKXEINGCl2mJnWIlx5wt0di
epykxBQI7hBg/IaGqB27EEMYM4xDvV6n/uspvP8E8XcaD4kd3i+MOJJjSn6sHBO9xwdfYh
nCh6TrHnk4yZubTeSo+0XG
-----END SSH SIGNATURE-----
";
        let wire = sshsig::unarmor(RSA256).map_err(Error::from)?;
        let envelope = sshsig::decode(&wire).map_err(Error::from)?;
        let reply = frame(&[&[14][..], &frame(envelope.signature)].concat());
        let mut stream = Mock {
            replies: &reply,
            ..Mock::default()
        };
        let flags = signing_flags(envelope.key)?;
        assert_eq!(
            sign(&mut stream, envelope.key, b"agent fixture\n", flags)?,
            RSA256
        );
        assert!(stream.requests.ends_with(&[0, 0, 0, 4]));
        Ok(())
    }

    #[test]
    fn agent_refusals_and_malformed_replies_fail_closed() {
        for reply in [
            0u32.to_be_bytes().to_vec(),
            u32::MAX.to_be_bytes().to_vec(),
            frame(&[5]),
            frame(&[6]),
            frame(&[12, 0, 0, 0, 0]),
            frame(&[12, 255, 255, 255, 255]),
            frame(&[12, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0, 0, 0, 1, 2]),
            frame(&[12, 0, 0, 0, 1, 0, 0, 0, 1, 2, 0, 0, 0, 0, 1]),
            frame(&[14, 0, 0, 0, 0]),
            frame(&[14, 0, 0, 0, 1, 1, 2]),
        ] {
            let stream = || Mock {
                replies: &reply,
                ..Mock::default()
            };
            assert!(require_identity(stream(), &[2]).is_err());
            assert!(request_signature(stream(), &[2], b"message", 0).is_err());
        }
    }
}
