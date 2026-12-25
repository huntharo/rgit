//! Drive real clients against a scripted v2 service under stream faults.
use super::*;
use crate::transport::{Options, SshRunner, SshService, SshSettings, SshTarget};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

const TIP: &str = "1111111111111111111111111111111111111111";

#[derive(Clone, Default)]
struct Script {
    seed: u64,
    /// Protocol for each session, defaulting to v2 with ref-in-want.
    downgrade_after: Option<usize>,
    /// End the byte stream after this many server bytes in one session.
    reset_at: Option<usize>,
    status: bool,
    pack: Vec<u8>,
    payload: usize,
    log: Arc<Mutex<Log>>,
}

#[derive(Default)]
struct Log {
    opened: usize,
    finished: usize,
    dropped: usize,
    commands: Vec<(usize, String)>,
    reads: usize,
    after_flush: bool,
}

impl Script {
    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Remote {
    script: Script,
    session: usize,
    v2: bool,
    input: Vec<u8>,
    output: VecDeque<u8>,
    sent: usize,
    ended: bool,
    finished: bool,
    random: u64,
}

fn packets(lines: &[&str]) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for line in lines {
        match *line {
            "0000" | "0001" => bytes.extend_from_slice(line.as_bytes()),
            line => pktline::append(&mut bytes, line.as_bytes())?,
        }
    }
    Ok(bytes)
}

impl SshRunner for Script {
    fn open(
        &self,
        _: &SshTarget,
        _: SshService,
        _: &SshSettings,
        _: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        let session = {
            let mut log = self.log();
            log.opened += 1;
            log.opened
        };
        let v2 = self.downgrade_after.is_none_or(|last| session <= last);
        let head = format!("{TIP} HEAD\0side-band-64k ofs-delta\n");
        let main = format!("{TIP} refs/heads/main\n");
        let greeting = if v2 {
            packets(&[
                "version 2\n",
                "ls-refs\n",
                "fetch=ref-in-want wait-for-done\n",
                "bundle-uri\n",
                "0000",
            ])
        } else {
            packets(&[&head, &main, "0000"])
        };
        Ok(Box::new(Remote {
            script: self.clone(),
            session,
            v2,
            input: Vec::new(),
            output: greeting.map_err(io::Error::other)?.into(),
            sent: 0,
            ended: false,
            finished: false,
            random: self.seed ^ session as u64,
        }))
    }
}

impl Remote {
    fn chunk(&mut self, len: usize) -> usize {
        self.random = self
            .random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        if self.script.seed == 0 {
            return len;
        }
        // Fragment both directions, including inside packet headers.
        len.min(1 + (self.random >> 33) as usize % 97)
    }

    fn respond(&mut self) -> Result<(), Error> {
        while let Some(end) = self.request()? {
            let request: Vec<u8> = self.input.drain(..end).collect();
            if request == b"0000" {
                self.ended = true;
                continue;
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let name = text
                .split("command=")
                .nth(1)
                .and_then(|tail| tail.split('\n').next())
                .unwrap_or("legacy")
                .to_owned();
            self.script.log().commands.push((self.session, name));
            let row = format!("{TIP} refs/heads/main\n");
            let reply = if text.contains("command=ls-refs") {
                packets(&[&row, "0000"])?
            } else if text.contains("command=bundle-uri") {
                packets(&["bundle.version=1\n", "0000"])?
            } else if !text.contains("0009done\n") {
                packets(&["acknowledgments\n", "NAK\n", "0000"])?
            } else {
                let mut bytes = packets(&["wanted-refs\n", &row, "0001", "packfile\n"])?;
                for chunk in self.script.pack.chunks(self.script.payload.max(1)) {
                    pktline::append(&mut bytes, &[&[1], chunk].concat())?;
                }
                bytes.extend_from_slice(b"0000");
                bytes
            };
            self.output.extend(reply);
        }
        Ok(())
    }

    /// The end of the first complete flush-terminated request.
    fn request(&self) -> Result<Option<usize>, Error> {
        let mut at = 0;
        while let Some(prefix) = self.input[at..].first_chunk::<4>() {
            match pktline::header(*prefix)? {
                Header::Flush => return Ok(Some(at + 4)),
                Header::Data(len) if self.input.len() >= at + 4 + len => at += 4 + len,
                Header::Data(_) => return Ok(None),
                _ => at += 4,
            }
        }
        Ok(None)
    }
}

impl Read for Remote {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.script.log().reads += 1;
        if self.output.is_empty() && !self.ended {
            // The real pipe would block here forever.
            return Err(io::Error::other("client read without a pending response"));
        }
        let mut len = self.chunk(buffer.len()).min(self.output.len());
        if let Some(limit) = self.script.reset_at {
            len = len.min(limit.saturating_sub(self.sent));
        }
        for slot in &mut buffer[..len] {
            *slot = self.output.pop_front().unwrap_or_default();
        }
        self.sent += len;
        Ok(len)
    }
}

impl Write for Remote {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.ended {
            self.script.log().after_flush = true;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let len = self.chunk(bytes.len());
        self.input.extend_from_slice(&bytes[..len]);
        if self.v2 {
            self.respond().map_err(io::Error::other)?;
        } else {
            self.ended = self.input.ends_with(b"0000");
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SshSession for Remote {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.finished = true;
        self.script.log().finished += 1;
        if self.script.status {
            Err(io::Error::other("SSH client exited with 42"))
        } else {
            Ok(())
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if !self.finished {
            self.script.log().dropped += 1;
        }
    }
}

struct Outcome {
    pack: Vec<u8>,
    opened: usize,
}

/// Discover, list bundles, negotiate in rounds and fetch with one peer.
fn exchange(script: &Script, haves: u8, expire: bool) -> Result<Outcome, Error> {
    let options = Options {
        ssh_runner: Some(Box::new(script.clone())),
        ..Options::default()
    };
    let mut conn = Connection::new(b"ssh://git@example.invalid/repo", None, &options, None)?;
    let policy = PromisorPolicy::None;
    let (refs, protocol) = ls_refs(&mut conn, false, &policy)?;
    bundle_uris(&mut conn, &policy)?;
    if expire
        && let Connection::Ssh(ssh) = &mut conn
        && let Some(idle) = &mut ssh.idle
    {
        idle.since = Instant::now()
            .checked_sub(MAX_IDLE)
            .ok_or(Error::Protocol("monotonic clock is too young"))?;
    }
    let tip = id(HashKind::Sha1, TIP.as_bytes())?;
    let haves: BTreeSet<_> = (0..haves).map(|n| Oid::Sha1([n; 20])).collect();
    let mut pack = Vec::new();
    let named: Vec<_> = refs.refs.iter().collect();
    let empty = BTreeSet::new();
    fetch(
        &mut conn,
        &policy,
        Some(protocol),
        &FetchRequest {
            hash: HashKind::Sha1,
            named: &named,
            wants: &BTreeSet::from([tip]),
            previous: &empty,
            depth: Depth::Keep,
            filter: None,
            haves: &haves,
        },
        false,
        &mut pack,
    )?;
    Ok(Outcome {
        pack,
        opened: script.log().opened,
    })
}

fn script(seed: u64, pack: usize, payload: usize) -> Script {
    Script {
        seed,
        pack: (0..pack).map(|n| (n * 31 % 251) as u8).collect(),
        payload,
        ..Script::default()
    }
}

#[test]
fn one_session_carries_every_command_of_a_fetch() -> Result<(), Error> {
    for seed in 0..64 {
        let script = script(seed, 5000, 1 + seed as usize * 7);
        let outcome = exchange(&script, 200, false)?;
        assert_eq!(outcome.pack, script.pack, "seed {seed}");
        assert_eq!(outcome.opened, 1, "seed {seed}");
        let log = script.log();
        assert_eq!((log.finished, log.dropped), (1, 0), "seed {seed}");
        assert!(!log.after_flush, "seed {seed}");
        let names: Vec<_> = log.commands.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(
            names,
            ["ls-refs", "bundle-uri", "fetch", "fetch", "fetch"],
            "seed {seed}"
        );
    }
    Ok(())
}

#[test]
fn an_expired_session_closes_before_its_replacement_opens() -> Result<(), Error> {
    let steady = script(3, 100, 40);
    assert_eq!(exchange(&steady, 0, true)?.opened, 2);
    let ended = {
        let log = steady.log();
        (log.finished, log.dropped)
    };
    assert_eq!(ended, (2, 0));

    // The replacement can reach another server. Never fetch by object ID when
    // discovery relied on ref-in-want.
    let downgraded = Script {
        downgrade_after: Some(1),
        ..script(4, 100, 40)
    };
    assert!(matches!(
        exchange(&downgraded, 0, true).map(|outcome| outcome.opened),
        Err(Error::Protocol("server lost Git protocol v2 ref-in-want"))
    ));
    assert_eq!(downgraded.log().dropped, 1);
    Ok(())
}

#[test]
fn resets_at_every_byte_abort_without_reusing_the_session() -> Result<(), Error> {
    let healthy = script(5, 300, 50);
    exchange(&healthy, 40, false)?;
    let mut failures = 0;
    for cut in 0.. {
        let script = Script {
            reset_at: Some(cut),
            ..script(5, 300, 50)
        };
        let result = exchange(&script, 40, false);
        let log = script.log();
        assert_eq!(log.opened, 1, "cut {cut}");
        assert_eq!(log.finished + log.dropped, 1, "cut {cut}");
        if let Ok(outcome) = result {
            assert_eq!(outcome.pack, script.pack);
            break;
        }
        failures += 1;
        assert_eq!(log.dropped, 1, "cut {cut}: an incomplete stream must abort");
    }
    assert!(failures > 300, "{failures}");
    Ok(())
}

#[test]
fn a_failed_exit_status_rejects_the_fetch_and_a_plain_listing() -> Result<(), Error> {
    let script = Script {
        status: true,
        ..script(6, 100, 40)
    };
    assert!(matches!(exchange(&script, 0, false), Err(Error::Io(_))));
    let options = Options {
        ssh_runner: Some(Box::new(script.clone())),
        ..Options::default()
    };
    let mut conn = Connection::new(b"ssh://git@example.invalid/repo", None, &options, None)?;
    ls_refs(&mut conn, false, &PromisorPolicy::None)?;
    assert!(matches!(conn.close(), Err(Error::Io(_))));
    // Nothing remains to close, and dropping the peer cannot report again.
    conn.close()?;
    assert_eq!(script.log().finished, 2);

    // An expired session reports its status before a replacement opens.
    let stale = Script {
        log: Arc::default(),
        ..script
    };
    assert!(matches!(exchange(&stale, 0, true), Err(Error::Io(_))));
    let log = stale.log();
    assert_eq!((log.opened, log.finished), (1, 1));
    Ok(())
}

#[test]
fn bundle_seeding_waits_for_the_discovery_exit_status() -> Result<(), Error> {
    use crate::transport::{bundle_uri, local::Peer};
    for status in [false, true] {
        let script = Script {
            status,
            ..script(7, 100, 40)
        };
        let options = Options {
            ssh_runner: Some(Box::new(script.clone())),
            ..Options::default()
        };
        let mut peer = Peer::open(b"ssh://git@example.invalid/repo", None, &options, None)?;
        peer.list_for_fetch(false)?;
        // No seeding follows an empty plan, so the session stays open.
        assert!(bundle_uri::plan(&mut peer, None, false, None)?.is_empty());
        assert_eq!(script.log().finished, 0);
        let uri = bundle_uri::validate("https://example.invalid/seed.bundle")?;
        let plan = bundle_uri::plan(&mut peer, Some(uri), true, None);
        assert_eq!(matches!(plan, Err(Error::Io(_))), status);
        assert_eq!(script.log().finished, 1);
    }
    Ok(())
}

#[test]
fn small_sideband_packets_do_not_cost_a_read_each() -> Result<(), Error> {
    let reads = |packets: usize| -> Result<usize, Error> {
        // Seed zero returns as much as the client asks for.
        let script = script(0, packets * 100, 100);
        assert_eq!(exchange(&script, 0, false)?.pack, script.pack);
        let reads = script.log().reads;
        Ok(reads)
    };
    let work = [reads(1_000)?, reads(2_000)?, reads(4_000)?];
    // 105 wire bytes per packet arrive 64 KiB at a time, plus a constant
    // number of control reads.
    for (packets, reads) in [1_000, 2_000, 4_000].into_iter().zip(work) {
        assert!(reads <= packets * 105 / 65_536 + 8, "{work:?}");
    }
    Ok(())
}
