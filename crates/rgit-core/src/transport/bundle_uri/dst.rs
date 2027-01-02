//! Replay completion orders and HTTP faults against the bundle downloader.
use super::*;
use crate::fsx::Root;
use std::{
    io::{BufRead, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

fn runs(default: u64) -> u64 {
    std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Clone, Copy, Debug)]
struct Model {
    len: u64,
    declared: bool,
    ranges: bool,
    /// The probe offers ranges but a range request is refused.
    refuses: bool,
    probe_fails: bool,
    body_fails: bool,
    satisfied: bool,
}

/// The specification is one connection and one bundle at a time.
fn sequential(jobs: &[Model], budget: u64, walk: bool) -> std::result::Result<usize, usize> {
    let mut used = 0;
    for (index, job) in jobs.iter().enumerate() {
        if job.probe_fails || job.body_fails || used + job.len > budget {
            return Err(index);
        }
        used += job.len;
        if walk && job.satisfied {
            return Ok(index + 1);
        }
    }
    Ok(jobs.len())
}

fn simulate(seed: u64) -> std::result::Result<(), String> {
    const THRESHOLD: u64 = 10;
    let mut rng = SplitMix(seed);
    let walk = rng.one_in(2);
    let faulty = rng.one_in(2);
    let jobs: Vec<_> = (0..1 + rng.below(MAX_BUNDLES as u64))
        .map(|_| Model {
            len: 1 + rng.below(60),
            declared: !rng.one_in(4),
            ranges: rng.one_in(2),
            refuses: rng.one_in(4),
            probe_fails: faulty && rng.one_in(10),
            body_fails: faulty && rng.one_in(10),
            satisfied: rng.one_in(5),
        })
        .collect();
    let sum: u64 = jobs.iter().map(|job| job.len).sum();
    let budget = if rng.one_in(3) {
        1 + rng.below(sum)
    } else {
        sum
    };
    let slots = 1 + rng.below(MAX_CONNECTIONS as u64) as usize;
    let mut plan = Fanout::new(jobs.len(), budget, THRESHOLD, MAX_CONNECTIONS as u64, walk);
    let mut running: Vec<Task> = Vec::new();
    let mut covered = vec![BTreeSet::new(); jobs.len()];
    let mut admitted = vec![0; jobs.len()];
    let mut steps = 0;
    let mut finished = false;
    while !finished || !running.is_empty() {
        steps += 1;
        if steps > 100 * jobs.len() {
            return Err("scheduler does not converge".into());
        }
        if !finished && running.len() < slots && (running.is_empty() || rng.one_in(2)) {
            match plan.next() {
                Step::Run(task) => {
                    let job = &jobs[task.job];
                    match task.work {
                        Work::Span(span) => {
                            if !job.ranges || span.total != job.len || span.end >= job.len {
                                return Err(format!("invalid span {span:?}"));
                            }
                            for byte in span.start..=span.end {
                                if !covered[task.job].insert(byte) {
                                    return Err(format!("byte {byte} requested twice"));
                                }
                            }
                            admitted[task.job] = job.len;
                        }
                        Work::Stream(limit) => {
                            if running.iter().any(|other| other.job == task.job) {
                                return Err("fallback raced a range request".into());
                            }
                            admitted[task.job] = if job.declared { limit } else { 0 };
                            if !job.declared
                                && jobs[..task.job]
                                    .iter()
                                    .zip(&admitted)
                                    .any(|(earlier, &size)| size != earlier.len)
                            {
                                return Err("unknown length started before its prefix".into());
                            }
                        }
                        Work::Probe | Work::OverBudget => {}
                    }
                    running.push(task);
                }
                Step::Wait if running.is_empty() => return Err("lost wakeup".into()),
                Step::Wait => {}
                Step::Done => finished = true,
            }
        } else if !running.is_empty() {
            // Complete an arbitrary request, not the oldest one.
            let task = running.swap_remove(rng.below(running.len() as u64) as usize);
            let job = &jobs[task.job];
            if !plan.active(&task) && rng.one_in(2) {
                plan.finish(&task, Outcome::Abandoned);
                continue;
            }
            // A header can arrive before the body, or before a late failure.
            let first = matches!(task.work, Work::Stream(_))
                || matches!(task.work, Work::Span(span) if span.start == 0);
            if job.satisfied && first && !job.refuses && rng.one_in(2) {
                plan.satisfied(task.job);
            }
            let outcome = match task.work {
                Work::Probe if job.probe_fails => Outcome::Failed,
                Work::Probe => Outcome::Probed {
                    len: job.declared.then_some(job.len),
                    ranges: job.ranges,
                },
                Work::OverBudget => Outcome::Failed,
                Work::Span(_) if job.refuses => {
                    covered[task.job].clear();
                    Outcome::Refused
                }
                Work::Span(_) | Work::Stream(_) if job.body_fails => Outcome::Failed,
                Work::Span(_) => Outcome::Part,
                Work::Stream(limit) if job.len > limit => Outcome::Failed,
                Work::Stream(_) => {
                    admitted[task.job] = job.len;
                    Outcome::Whole(job.len)
                }
            };
            let complete = plan.finish(&task, outcome);
            if complete && outcome == Outcome::Part && covered[task.job].len() as u64 != job.len {
                return Err("range download completed with a hole".into());
            }
            if complete && job.satisfied {
                plan.satisfied(task.job);
            }
        }
        if admitted.iter().sum::<u64>() > budget {
            return Err("scratch bytes exceed the budget".into());
        }
    }
    let expected = sequential(&jobs, budget, walk);
    let actual = plan.result();
    // Without an ordered walk, several failures can race. Any of them is
    // final, but success and the first failure's existence must agree.
    let agrees = if walk {
        actual == expected
    } else {
        actual.is_ok() == expected.is_ok()
    };
    if agrees {
        Ok(())
    } else {
        Err(format!(
            "expected {expected:?}, got {actual:?}: walk={walk} budget={budget} {jobs:?}"
        ))
    }
}

#[test]
fn every_completion_order_matches_a_sequential_download() {
    for seed in 0..runs(4000) {
        let result = simulate(seed);
        assert!(result.is_ok(), "seed {seed}: {result:?}");
    }
}

#[test]
fn request_count_is_linear_in_the_bundle_count() {
    let requests = |bundles: usize| {
        let mut plan = Fanout::new(bundles, u64::MAX, 1024, MAX_CONNECTIONS as u64, false);
        let mut count = 0;
        while let Step::Run(task) = plan.next() {
            count += 1;
            let outcome = match task.work {
                Work::Probe => Outcome::Probed {
                    len: Some(1 << 30),
                    ranges: true,
                },
                _ => Outcome::Part,
            };
            plan.finish(&task, outcome);
        }
        assert_eq!(plan.result(), Ok(bundles));
        count
    };
    assert_eq!([4, 8, 16].map(requests), [20, 40, 80]);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    HeadRejected,
    HeadZeroLength,
    HeadRedirect,
    NoRanges,
    UnknownLength,
    WeakValidator,
    RangeIgnored,
    RangeUnsatisfiable,
    RangeRedirect,
    RangeTruncated,
    RangeShortUnsized,
    RangeShifted,
    RangeRotated,
    RangeEncoded,
    BodyRedirect,
    BodyTruncated,
    BodyReset,
    BodyMissing,
    BodyLarger,
}

impl Fault {
    const ALL: [Self; 20] = [
        Self::None,
        Self::HeadRejected,
        Self::HeadZeroLength,
        Self::HeadRedirect,
        Self::NoRanges,
        Self::UnknownLength,
        Self::WeakValidator,
        Self::RangeIgnored,
        Self::RangeUnsatisfiable,
        Self::RangeRedirect,
        Self::RangeTruncated,
        Self::RangeShortUnsized,
        Self::RangeShifted,
        Self::RangeRotated,
        Self::RangeEncoded,
        Self::BodyRedirect,
        Self::BodyTruncated,
        Self::BodyReset,
        Self::BodyMissing,
        Self::BodyLarger,
    ];

    /// Whether RFC 9110 lets a client still obtain one exact representation.
    fn recoverable(self) -> bool {
        matches!(
            self,
            Self::None
                | Self::HeadRejected
                | Self::HeadZeroLength
                | Self::NoRanges
                | Self::UnknownLength
                | Self::WeakValidator
                | Self::RangeIgnored
                | Self::RangeUnsatisfiable
        )
    }
}

struct Site {
    bodies: Vec<(Vec<u8>, Fault)>,
    log: Mutex<Vec<String>>,
    live: AtomicUsize,
    peak: AtomicUsize,
    /// Hold body responses until this many are open at once.
    gate: usize,
    open: Mutex<usize>,
    opened: Condvar,
    /// Hold the first range until the others have been written.
    reorder: bool,
    /// Never finish these bodies until the client disconnects.
    stall: BTreeSet<usize>,
}

impl Site {
    fn new(bodies: Vec<(Vec<u8>, Fault)>) -> Self {
        Self {
            bodies,
            log: Mutex::default(),
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            gate: 0,
            open: Mutex::new(0),
            opened: Condvar::new(),
            reorder: false,
            stall: BTreeSet::new(),
        }
    }

    fn arrive(&self, until: usize) -> bool {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        *open += 1;
        self.opened.notify_all();
        let (open, _) = self
            .opened
            .wait_timeout_while(open, Duration::from_secs(10), |open| *open < until)
            .unwrap_or_else(PoisonError::into_inner);
        *open >= until
    }

    fn requests(&self, prefix: &str) -> usize {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|line| line.starts_with(prefix))
            .count()
    }

    fn answer(&self, mut socket: TcpStream) -> Result {
        socket.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut reader = BufReader::new(socket.try_clone()?);
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut words = line.split_whitespace();
        let method = words.next().ok_or("method")?.to_owned();
        let path = words.next().ok_or("path")?.to_owned();
        let mut range = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? <= 2 {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("range")
            {
                let (start, end) = value
                    .trim()
                    .strip_prefix("bytes=")
                    .and_then(|value| value.split_once('-'))
                    .ok_or("range")?;
                range = Some((start.parse::<usize>()?, end.parse::<usize>()?));
            }
        }
        let kind = if range.is_some() { "RANGE" } else { &method };
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{kind} {path}"));
        let index: usize = path.trim_start_matches('/').parse()?;
        let (body, fault) = &self.bodies[index];
        let len = body.len();
        let moved =
            "HTTP/1.1 302 Found\r\nLocation: /0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let etag = match fault {
            Fault::WeakValidator => "W/\"v1\"",
            _ => "\"v1\"",
        };
        if method == "HEAD" {
            let reply = match fault {
                Fault::HeadRejected => {
                    "HTTP/1.1 405 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                Fault::HeadRedirect => moved.into(),
                Fault::HeadZeroLength => {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                Fault::UnknownLength => "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into(),
                Fault::NoRanges
                | Fault::BodyRedirect
                | Fault::BodyTruncated
                | Fault::BodyReset
                | Fault::BodyMissing
                | Fault::BodyLarger => {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                }
                _ => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                ),
            };
            socket.write_all(reply.as_bytes())?;
            return Ok(());
        }
        if self.gate != 0 && !self.arrive(self.gate) {
            return Err("downloads did not overlap".into());
        }
        if self.stall.contains(&index) {
            socket.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )?;
            // Trickle until the client abandons this response.
            for byte in body {
                socket.write_all(&[*byte])?;
                std::thread::sleep(Duration::from_millis(1));
            }
            return Ok(());
        }
        if let Some((start, end)) = range {
            match fault {
                Fault::RangeUnsatisfiable => {
                    socket.write_all(
                        b"HTTP/1.1 416 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )?;
                    return Ok(());
                }
                Fault::RangeRedirect => {
                    socket.write_all(moved.as_bytes())?;
                    return Ok(());
                }
                Fault::RangeIgnored => {}
                _ => {
                    let count = len.div_ceil(THRESHOLD as usize).clamp(2, MAX_CONNECTIONS);
                    if self.reorder && start == 0 && !self.arrive(count) {
                        return Err("later ranges did not arrive first".into());
                    }
                    let shift = usize::from(*fault == Fault::RangeShifted);
                    let tag = if *fault == Fault::RangeRotated {
                        "\"v2\""
                    } else {
                        etag
                    };
                    let encoding = if *fault == Fault::RangeEncoded {
                        "Content-Encoding: gzip\r\n"
                    } else {
                        ""
                    };
                    // The body then ends at the connection close.
                    let size = if *fault == Fault::RangeShortUnsized {
                        String::new()
                    } else {
                        format!("Content-Length: {}\r\n", end + 1 - start)
                    };
                    write!(
                        socket,
                        "HTTP/1.1 206 Partial\r\nContent-Range: bytes {}-{end}/{len}\r\n{encoding}ETag: {tag}\r\n{size}Connection: close\r\n\r\n",
                        start + shift
                    )?;
                    let stop = if matches!(fault, Fault::RangeTruncated | Fault::RangeShortUnsized)
                    {
                        end
                    } else {
                        end + 1
                    };
                    socket.write_all(&body[start..stop])?;
                    if self.reorder && start != 0 {
                        self.arrive(0);
                    }
                    return Ok(());
                }
            }
        }
        match fault {
            Fault::BodyRedirect => socket.write_all(moved.as_bytes())?,
            Fault::BodyMissing => socket
                .write_all(b"HTTP/1.1 404 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?,
            Fault::UnknownLength => {
                socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
                socket.write_all(body)?;
            }
            _ => {
                let declared = len + usize::from(*fault == Fault::BodyLarger) * (BUDGET as usize);
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
                )?;
                let sent = match fault {
                    Fault::BodyTruncated => len - 1,
                    Fault::BodyReset => len / 2,
                    _ => len,
                };
                socket.write_all(&body[..sent])?;
            }
        }
        Ok(())
    }
}

const THRESHOLD: u64 = 40_000;
const BUDGET: u64 = 8 * 1024 * 1024;

struct Fixture {
    site: Arc<Site>,
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<Vec<String>>>,
}

impl Fixture {
    fn new(site: Site) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let site = Arc::new(site);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let site = Arc::clone(&site);
            let stop = Arc::clone(&stop);
            move || {
                let failures = Mutex::new(Vec::new());
                thread::scope(|scope| {
                    for socket in listener.incoming().flatten() {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        scope.spawn(|| {
                            let live = site.live.fetch_add(1, Ordering::SeqCst) + 1;
                            site.peak.fetch_max(live, Ordering::SeqCst);
                            let result = site.answer(socket);
                            site.live.fetch_sub(1, Ordering::SeqCst);
                            // A client can close a response it no longer needs.
                            if let Err(error) = result
                                && !error.is::<io::Error>()
                            {
                                failures
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(error.to_string());
                            }
                        });
                    }
                });
                failures
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner)
            }
        });
        Ok(Self {
            site,
            url,
            stop,
            thread: Some(thread),
        })
    }

    fn finish(mut self) -> Vec<String> {
        self.halt()
    }

    fn halt(&mut self) -> Vec<String> {
        self.stop.store(true, Ordering::Release);
        if let Ok(socket) = TcpStream::connect(self.url.trim_start_matches("http://")) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }

    fn run(
        &self,
        budget: u64,
        ready: Option<Ready<'_>>,
        cancel: &Cancellation,
    ) -> Result<std::result::Result<Vec<Vec<u8>>, Error>> {
        let temp = tempfile::tempdir()?;
        let scratch = Anchor::open(temp.path(), Root::Worktree)?;
        let options = Options::default();
        let http = HttpAgent::new(
            &options,
            Scheme::Http,
            crate::transport::HttpCongestionControl::Auto,
        );
        let uris = (0..self.site.bodies.len())
            .map(|index| parse_url(&format!("{}/{index}", self.url), true))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let count = Downloads {
            agent: &http,
            version_entries: &[],
            scratch: &scratch,
            cancel,
            threshold: THRESHOLD,
            ready,
        }
        .run(uris.iter(), budget);
        Ok(match count {
            Err(error) => Err(error),
            Ok(count) => Ok((0..count)
                .map(|index| std::fs::read(temp.path().join(format!("bundle-{index}"))))
                .collect::<io::Result<_>>()?),
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.halt();
        }
    }
}

fn body(rng: &mut SplitMix, len: usize) -> Vec<u8> {
    (0..len).map(|_| rng.next() as u8).collect()
}

#[test]
fn http_faults_fall_back_or_fail_closed() -> Result {
    for fault in Fault::ALL {
        let mut rng = SplitMix(fault as u64);
        // Both neighbours stay healthy, so only the fault decides.
        let bodies: Vec<_> = [Fault::None, fault, Fault::NoRanges]
            .into_iter()
            .map(|fault| (body(&mut rng, 100_000), fault))
            .collect();
        let expected: Vec<_> = bodies.iter().map(|(bytes, _)| bytes.clone()).collect();
        let fixture = Fixture::new(Site::new(bodies))?;
        let actual = fixture.run(BUDGET, None, &Cancellation::default())?;
        let site = Arc::clone(&fixture.site);
        assert!(fixture.finish().is_empty(), "{fault:?}");
        match actual {
            Ok(actual) => assert!(fault.recoverable() && actual == expected, "{fault:?}"),
            Err(error) => {
                assert!(!fault.recoverable(), "{fault:?}: {error}");
                let typed = match fault {
                    Fault::HeadRedirect | Fault::RangeRedirect | Fault::BodyRedirect => {
                        matches!(error, Error::InvalidBundleUri)
                    }
                    Fault::RangeShortUnsized
                    | Fault::RangeShifted
                    | Fault::RangeRotated
                    | Fault::RangeEncoded => matches!(error, Error::BundleChanged),
                    Fault::BodyMissing => matches!(error, Error::HttpStatus(404)),
                    _ => true,
                };
                assert!(typed, "{fault:?}: {error:?}");
            }
        }
        // The healthy first bundle is requested once, never as a redirect.
        assert_eq!(site.requests("HEAD /0"), 1, "{fault:?}");
        assert!(site.requests("GET /0") == 0, "{fault:?}");
        let fallback = matches!(fault, Fault::RangeIgnored | Fault::RangeUnsatisfiable);
        if fallback {
            assert_eq!(site.requests("GET /1"), 1, "{fault:?}");
        }
        assert!(site.peak.load(Ordering::SeqCst) <= MAX_CONNECTIONS + 1);
    }
    Ok(())
}

#[test]
fn seeded_fault_combinations_match_the_sequential_result() -> Result {
    for seed in 0..runs(24) {
        let mut rng = SplitMix(seed);
        let bodies: Vec<_> = (0..1 + rng.below(6))
            .map(|_| {
                let fault = if rng.one_in(3) {
                    Fault::ALL[rng.below(Fault::ALL.len() as u64) as usize]
                } else {
                    [Fault::None, Fault::NoRanges, Fault::UnknownLength][rng.below(3) as usize]
                };
                let len = 2 + rng.below(200_000) as usize;
                (body(&mut rng, len), fault)
            })
            .collect();
        // A small body never uses ranges, which hides a range-only fault.
        let healthy = bodies.iter().all(|(bytes, fault)| {
            fault.recoverable()
                || (bytes.len() as u64) < THRESHOLD
                    && matches!(
                        fault,
                        Fault::RangeRedirect
                            | Fault::RangeTruncated
                            | Fault::RangeShortUnsized
                            | Fault::RangeShifted
                            | Fault::RangeRotated
                            | Fault::RangeEncoded
                    )
        });
        let shape: Vec<_> = bodies.iter().map(|(b, f)| (b.len(), *f)).collect();
        let expected: Vec<_> = bodies.iter().map(|(bytes, _)| bytes.clone()).collect();
        let fixture = Fixture::new(Site::new(bodies))?;
        let actual = fixture.run(BUDGET, None, &Cancellation::default())?;
        assert!(fixture.finish().is_empty(), "seed {seed}");
        assert_eq!(actual.is_ok(), healthy, "seed {seed} {shape:?}: {actual:?}");
        if let Ok(actual) = actual {
            assert!(actual == expected, "seed {seed} {shape:?}");
        }
    }
    Ok(())
}

#[test]
fn bundles_overlap_within_the_connection_limit() -> Result {
    let mut rng = SplitMix(1);
    let bodies: Vec<_> = (0..MAX_BUNDLES)
        .map(|_| (body(&mut rng, 9_000), Fault::NoRanges))
        .collect();
    let expected: Vec<_> = bodies.iter().map(|(bytes, _)| bytes.clone()).collect();
    // A serial client would never open the second body.
    let fixture = Fixture::new(Site {
        gate: MAX_CONNECTIONS,
        ..Site::new(bodies)
    })?;
    let actual = fixture.run(BUDGET, None, &Cancellation::default())??;
    assert!(actual == expected);
    let site = Arc::clone(&fixture.site);
    assert_eq!(fixture.finish(), [""; 0]);
    assert_eq!(site.requests("HEAD"), MAX_BUNDLES);
    assert_eq!(site.requests("GET"), MAX_BUNDLES);
    Ok(())
}

#[test]
fn ranges_arriving_in_reverse_order_reassemble_one_bundle() -> Result {
    let bytes = body(&mut SplitMix(2), 200_001);
    let fixture = Fixture::new(Site {
        reorder: true,
        ..Site::new(vec![(bytes.clone(), Fault::None)])
    })?;
    let actual = fixture.run(BUDGET, None, &Cancellation::default())??;
    assert!(actual == [bytes]);
    let site = Arc::clone(&fixture.site);
    assert_eq!(fixture.finish(), [""; 0]);
    assert_eq!(site.requests("RANGE"), MAX_CONNECTIONS);
    assert_eq!(site.requests("GET"), 0);
    Ok(())
}

#[test]
fn the_budget_covers_the_whole_list() -> Result {
    let mut rng = SplitMix(3);
    for fault in [Fault::None, Fault::NoRanges, Fault::UnknownLength] {
        let bodies: Vec<_> = (0..4).map(|_| (body(&mut rng, 50_000), fault)).collect();
        for (budget, fits) in [(200_000, true), (199_999, false), (1, false)] {
            let fixture = Fixture::new(Site::new(bodies.clone()))?;
            let actual = fixture.run(budget, None, &Cancellation::default())?;
            assert_eq!(actual.is_ok(), fits, "{fault:?} {budget}: {actual:?}");
            assert_eq!(fixture.finish(), [""; 0]);
        }
    }
    Ok(())
}

#[test]
fn an_ordered_walk_abandons_bundles_it_does_not_need() -> Result {
    let mut rng = SplitMix(4);
    // Entry 1 is self-contained. Older entries stall or no longer exist.
    let bodies = vec![
        (body(&mut rng, 30_000), Fault::NoRanges),
        (
            [b"stop".as_slice(), &body(&mut rng, 150_000)].concat(),
            Fault::None,
        ),
        (body(&mut rng, 2_000_000), Fault::NoRanges),
        (body(&mut rng, 30_000), Fault::BodyMissing),
        (body(&mut rng, 30_000), Fault::HeadRedirect),
    ];
    let expected: Vec<_> = bodies[..2].iter().map(|(bytes, _)| bytes.clone()).collect();
    let fixture = Fixture::new(Site {
        stall: BTreeSet::from([2]),
        ..Site::new(bodies)
    })?;
    let ready = |file: &mut File| {
        let mut prefix = [0; 4];
        file.read_exact(&mut prefix)?;
        Ok(&prefix == b"stop")
    };
    let actual = fixture.run(BUDGET, Some(&ready), &Cancellation::default())??;
    assert!(actual == expected);
    assert_eq!(fixture.finish(), [""; 0]);
    Ok(())
}

#[test]
fn cancellation_releases_every_connection() -> Result {
    let mut rng = SplitMix(5);
    let bodies: Vec<_> = (0..6)
        .map(|_| (body(&mut rng, 100_000), Fault::NoRanges))
        .collect();
    let fixture = Fixture::new(Site::new(bodies))?;
    let cancel = Cancellation::default();
    let stop = |_: &mut File| {
        cancel.cancel();
        Ok(false)
    };
    assert!(matches!(
        fixture.run(BUDGET, Some(&stop), &cancel)?,
        Err(Error::Cancelled)
    ));
    assert_eq!(fixture.finish(), [""; 0]);
    Ok(())
}

#[test]
fn a_worker_panic_is_an_error_instead_of_a_hang() -> Result {
    let mut rng = SplitMix(6);
    let bodies: Vec<_> = (0..6)
        .map(|_| (body(&mut rng, 10_000), Fault::NoRanges))
        .collect();
    let fixture = Fixture::new(Site::new(bodies))?;
    let broken = |_: &mut File| -> std::result::Result<bool, Error> {
        std::panic::resume_unwind(Box::new("header check"))
    };
    let result = fixture.run(BUDGET, Some(&broken), &Cancellation::default())?;
    assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
    assert_eq!(fixture.finish(), [""; 0]);
    Ok(())
}

#[test]
fn a_token_list_is_walked_newest_first_in_either_mode() -> Result {
    for mode in ["all", "any"] {
        let lines: Vec<_> = [
            "bundle.version=1".to_owned(),
            format!("bundle.mode={mode}"),
            "bundle.heuristic=creationToken".into(),
            "bundle.b.uri=https://cdn.test/b".into(),
            "bundle.b.creationToken=2".into(),
            "bundle.a.uri=https://cdn.test/a".into(),
            "bundle.a.creationToken=1".into(),
            "bundle.c.uri=https://cdn.test/c".into(),
            "bundle.c.creationToken=2".into(),
        ]
        .into_iter()
        .map(String::into_bytes)
        .collect();
        let plan = parse_list(&lines, None)?;
        let paths: Vec<_> = plan.entries.iter().map(|entry| entry.uri.path()).collect();
        assert!(plan.walk);
        assert_eq!(paths, ["/b", "/c", "/a"], "{mode}");
    }
    Ok(())
}
