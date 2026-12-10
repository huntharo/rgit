//! Git filter process v2 over an injected byte stream.

use std::io::{self, Read, Write};

use rgit_kernel::pktline::{self, Header, MAX_PACKET};

use super::{Direction, OUTPUT_LIMIT, Session};

const PAYLOAD: usize = MAX_PACKET - 4;
const HEADERS: usize = 32;
const HEADER_BYTES: usize = 256 * 1024;

pub(super) struct Process {
    session: Box<dyn Session>,
    clean: bool,
    smudge: bool,
    delay: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Data(Vec<u8>),
    Delayed,
    Error,
    Abort,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Success,
    Delayed,
    Error,
    Abort,
}

impl Process {
    pub(super) fn start(session: Box<dyn Session>) -> io::Result<Self> {
        let mut process = Self {
            session,
            clean: false,
            smudge: false,
            delay: false,
        };
        let result = process.handshake();
        if result.is_err() {
            process.cancel();
        }
        result.map(|()| process)
    }

    fn handshake(&mut self) -> io::Result<()> {
        self.send(b"git-filter-client\n")?;
        self.send(b"version=2\n")?;
        self.flush_section()?;
        if self.packet()?.as_deref() != Some(b"git-filter-server\n")
            || self.packet()?.as_deref() != Some(b"version=2\n")
            || self.packet()?.is_some()
        {
            return Err(invalid("invalid filter handshake"));
        }
        for capability in [
            b"capability=clean\n".as_slice(),
            b"capability=smudge\n",
            b"capability=delay\n",
        ] {
            self.send(capability)?;
        }
        self.flush_section()?;
        for (key, value) in self.headers(3)? {
            let enabled = match (key.as_slice(), value.as_slice()) {
                (b"capability", b"clean") => &mut self.clean,
                (b"capability", b"smudge") => &mut self.smudge,
                (b"capability", b"delay") => &mut self.delay,
                _ => return Err(invalid("unknown filter capability")),
            };
            if std::mem::replace(enabled, true) {
                return Err(invalid("duplicate filter capability"));
            }
        }
        Ok(())
    }

    pub(super) fn supports(&self, direction: Direction) -> bool {
        match direction {
            Direction::Clean => self.clean,
            Direction::Smudge => self.smudge,
        }
    }

    pub(super) fn convert(
        &mut self,
        direction: Direction,
        path: &[u8],
        input: &[u8],
        allow_delay: bool,
    ) -> io::Result<Reply> {
        let delay = allow_delay && self.delay && direction == Direction::Smudge;
        if path.is_empty() || path.contains(&0) || path.len() > PAYLOAD - b"pathname=\n".len() {
            return Err(invalid("invalid filter pathname"));
        }
        self.send(match direction {
            Direction::Clean => b"command=clean\n",
            Direction::Smudge => b"command=smudge\n",
        })?;
        self.send(&[b"pathname=", path, b"\n"].concat())?;
        if delay {
            self.send(b"can-delay=1\n")?;
        }
        self.end_section()?;
        for part in input.chunks(PAYLOAD) {
            self.send(part)?;
        }
        self.flush_section()?;

        match self.status(None)? {
            Status::Error => Ok(Reply::Error),
            Status::Abort => Ok(Reply::Abort),
            Status::Delayed if delay => Ok(Reply::Delayed),
            Status::Delayed => Err(invalid("unexpected delayed filter response")),
            Status::Success => {
                let mut data = Vec::new();
                while let Some(packet) = self.packet()? {
                    if packet.is_empty() || packet.len() > OUTPUT_LIMIT - data.len() {
                        return Err(invalid("invalid filter output size"));
                    }
                    data.try_reserve(packet.len()).map_err(io::Error::other)?;
                    data.extend_from_slice(&packet);
                }
                match self.status(Some(Status::Success))? {
                    Status::Success => Ok(Reply::Data(data)),
                    Status::Error => Ok(Reply::Error),
                    Status::Abort => Ok(Reply::Abort),
                    Status::Delayed => Err(invalid("unexpected final filter status")),
                }
            }
        }
    }

    pub(super) fn available(&mut self, count: usize, bytes: usize) -> io::Result<Vec<Vec<u8>>> {
        self.send(b"command=list_available_blobs\n")?;
        self.flush_section()?;
        let mut paths = Vec::new();
        let mut total = 0usize;
        while let Some(packet) = self.packet()? {
            let (key, value) = pair(&packet)?;
            total = total.saturating_add(value.len());
            if key != b"pathname" || value.is_empty() || paths.len() == count || total > bytes {
                return Err(invalid("invalid available filter pathname"));
            }
            paths.push(value.to_vec());
        }
        if self.status(None)? != Status::Success {
            return Err(invalid("filter could not list available paths"));
        }
        Ok(paths)
    }

    pub(super) fn cancel(&mut self) {
        self.session.cancel();
    }

    fn status(&mut self, default: Option<Status>) -> io::Result<Status> {
        let mut status = None;
        for (key, value) in self.headers(HEADERS)? {
            if key != b"status" {
                continue;
            }
            if status.is_some() {
                return Err(invalid("duplicate filter status"));
            }
            status = Some(match value.as_slice() {
                b"success" => Status::Success,
                b"error" => Status::Error,
                b"abort" => Status::Abort,
                b"delayed" => Status::Delayed,
                _ => return Err(invalid("unknown filter status")),
            });
        }
        status
            .or(default)
            .ok_or_else(|| invalid("missing filter status"))
    }

    fn headers(&mut self, count: usize) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut headers = Vec::new();
        let mut bytes = 0;
        while let Some(packet) = self.packet()? {
            bytes += packet.len();
            if headers.len() == count || bytes > HEADER_BYTES {
                return Err(invalid("filter headers exceed limits"));
            }
            let (key, value) = pair(&packet)?;
            if value.iter().any(u8::is_ascii_control) {
                return Err(invalid("invalid filter header value"));
            }
            headers.push((key.to_vec(), value.to_vec()));
        }
        Ok(headers)
    }

    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut packet = Vec::new();
        pktline::append(&mut packet, payload).map_err(|_| invalid("filter packet too large"))?;
        self.session.write_all(&packet)
    }

    fn end_section(&mut self) -> io::Result<()> {
        self.session.write_all(b"0000")
    }

    fn flush_section(&mut self) -> io::Result<()> {
        self.end_section()?;
        self.session.flush()
    }

    fn packet(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut raw = [0; 4];
        self.session.read_exact(&mut raw)?;
        match pktline::header(raw) {
            Ok(Header::Flush) => Ok(None),
            Ok(Header::Data(len)) => {
                let mut packet = vec![0; len];
                self.session.read_exact(&mut packet)?;
                Ok(Some(packet))
            }
            Ok(Header::Delimiter | Header::ResponseEnd) | Err(_) => {
                Err(invalid("invalid filter packet header"))
            }
        }
    }
}

fn pair(packet: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let line = packet
        .strip_suffix(b"\n")
        .ok_or_else(|| invalid("unterminated filter header"))?;
    let equals = line
        .iter()
        .position(|&byte| byte == b'=')
        .ok_or_else(|| invalid("filter header has no value"))?;
    let key = &line[..equals];
    let value = &line[equals + 1..];
    if key.is_empty()
        || !key
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
        || value.contains(&0)
    {
        return Err(invalid("invalid filter header"));
    }
    Ok((key, value))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, io::Cursor, rc::Rc};

    use super::*;

    #[derive(Default)]
    struct Observed {
        writes: Vec<u8>,
        cancelled: bool,
        broken: bool,
    }

    struct Script {
        response: Cursor<Vec<u8>>,
        observed: Rc<RefCell<Observed>>,
    }

    impl Read for Script {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.response.read(bytes)
        }
    }

    impl Write for Script {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut observed = self.observed.borrow_mut();
            if observed.broken {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            observed.writes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Session for Script {
        fn cancel(&mut self) {
            self.observed.borrow_mut().cancelled = true;
        }
    }

    fn packets(payloads: &[Option<&[u8]>]) -> Vec<u8> {
        let mut wire = Vec::new();
        for payload in payloads {
            if let Some(payload) = payload {
                wire.extend(format!("{:04x}", payload.len() + 4).bytes());
                wire.extend_from_slice(payload);
            } else {
                wire.extend_from_slice(b"0000");
            }
        }
        wire
    }

    fn handshake() -> Vec<u8> {
        packets(&[
            Some(b"git-filter-server\n"),
            Some(b"version=2\n"),
            None,
            Some(b"capability=clean\n"),
            Some(b"capability=smudge\n"),
            Some(b"capability=delay\n"),
            None,
        ])
    }

    fn start(response: Vec<u8>) -> (io::Result<Process>, Rc<RefCell<Observed>>) {
        let observed = Rc::new(RefCell::new(Observed::default()));
        let session = Script {
            response: Cursor::new(response),
            observed: Rc::clone(&observed),
        };
        (Process::start(Box::new(session)), observed)
    }

    #[test]
    fn filter_packet_and_header_failures_remain_distinguishable() -> io::Result<()> {
        for malformed in [
            b"ffff".as_slice(),
            b"fff1",
            b"0003",
            b"0002",
            b"0001",
            b"g005",
            b"00040000",
            b"0000",
            b"0008abc",
            b"00",
        ] {
            let (process, _) = start([handshake().as_slice(), malformed].concat());
            let error = process?
                .convert(Direction::Clean, b"path", b"", false)
                .err()
                .map(|error| error.kind());
            let incomplete = matches!(malformed, b"0008abc" | b"00");
            assert_eq!(
                error,
                Some(if incomplete {
                    io::ErrorKind::UnexpectedEof
                } else {
                    io::ErrorKind::InvalidData
                }),
                "{malformed:?}"
            );
        }

        for malformed in [
            b"\n".as_slice(),
            b"status\n",
            b"status=success",
            b"=success\n",
            b"st atus=success\n",
            b"status=\n",
            b"status=success=again\n",
            b"status=success\0\n",
            b"status=success\r\n",
            b"status=unexpected\n",
        ] {
            let response = packets(&[Some(malformed), None]);
            let (process, _) = start([handshake(), response].concat());
            assert_eq!(
                process?
                    .convert(Direction::Clean, b"path", b"", false)
                    .err()
                    .map(|error| error.kind()),
                Some(io::ErrorKind::InvalidData),
                "{malformed:?}"
            );
        }
        let response = packets(&[Some(b"status=success\n"), Some(b"status=error\n"), None]);
        let (process, _) = start([handshake(), response].concat());
        assert!(
            process?
                .convert(Direction::Clean, b"path", b"", false)
                .is_err()
        );
        let too_many = [Some(b"unknown=value\n".as_slice()); HEADERS + 1];
        let (process, _) = start([handshake(), packets(&too_many)].concat());
        assert!(
            process?
                .convert(Direction::Clean, b"path", b"", false)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn filter_packets_split_at_the_payload_boundary() -> io::Result<()> {
        for size in [0, 1, PAYLOAD - 1, PAYLOAD, PAYLOAD + 1, PAYLOAD * 2 + 1] {
            let input = vec![0xd4; size];
            let mut result = packets(&[Some(b"status=success\n"), None]);
            for chunk in input.chunks(PAYLOAD) {
                result.extend(packets(&[Some(chunk)]));
            }
            result.extend_from_slice(b"00000000");
            let (process, observed) = start([handshake(), result].concat());
            let mut process = process?;
            observed.borrow_mut().writes.clear();
            let reply = process.convert(Direction::Smudge, b"dir/a=b.bin", &input, true)?;
            assert_eq!(reply, Reply::Data(input.clone()));
            let mut expected = packets(&[
                Some(b"command=smudge\n"),
                Some(b"pathname=dir/a=b.bin\n"),
                Some(b"can-delay=1\n"),
                None,
            ]);
            for chunk in input.chunks(PAYLOAD) {
                expected.extend(packets(&[Some(chunk)]));
            }
            expected.extend_from_slice(b"0000");
            assert_eq!(observed.borrow().writes, expected);
        }
        Ok(())
    }

    #[test]
    fn filter_handshake_cancels_and_broken_pipe_is_preserved() -> io::Result<()> {
        let (process, observed) = start(packets(&[
            Some(b"git-filter-server\n"),
            Some(b"version=1\n"),
            None,
        ]));
        assert!(process.is_err());
        assert!(observed.borrow().cancelled);
        let (process, observed) = start(handshake());
        let mut process = process?;
        observed.borrow_mut().broken = true;
        assert_eq!(
            process
                .convert(Direction::Clean, b"path", b"", false)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::BrokenPipe)
        );
        process.cancel();
        assert!(observed.borrow().cancelled);
        Ok(())
    }
}
