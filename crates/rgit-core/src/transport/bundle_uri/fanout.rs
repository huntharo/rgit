//! Decide which bundle request runs next. This module performs no I/O, so
//! tests can replay any completion order against the production scheduler.
use std::collections::VecDeque;

/// An inclusive byte interval of a representation with a known length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub start: u64,
    pub end: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    Probe,
    Span(Span),
    /// The whole body on one connection, holding at most this many bytes.
    Stream(u64),
    /// The declared length does not fit. The caller supplies the error.
    OverBudget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Task {
    pub job: usize,
    pub work: Work,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Run(Task),
    /// Another task must finish first.
    Wait,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// A length the server declared, and whether it can serve intervals of it.
    Probed {
        len: Option<u64>,
        ranges: bool,
    },
    Part,
    /// The server answered a range request with something else.
    Refused,
    Whole(u64),
    Failed,
    /// The task stopped early because its result is no longer needed.
    Abandoned,
}

enum State {
    New,
    Busy,
    Ready { ranges: bool },
    Parts { left: VecDeque<Span>, refused: bool },
    Complete,
}

struct Job {
    state: State,
    running: usize,
    /// Declared or received length. Bodies start in list order, so every
    /// earlier job's size is known when this one is checked.
    size: Option<u64>,
    started: bool,
}

/// Bounded downloads for an ordered bundle list. At most `budget` bytes are
/// admitted across every body that starts, including bodies later discarded.
pub(super) struct Fanout {
    jobs: Vec<Job>,
    budget: u64,
    threshold: u64,
    connections: u64,
    /// Stop at the first bundle, in list order, that needs no other bundle.
    walk: bool,
    end: usize,
    failed: Option<usize>,
}

impl Fanout {
    pub fn new(jobs: usize, budget: u64, threshold: u64, connections: u64, walk: bool) -> Self {
        Self {
            jobs: (0..jobs)
                .map(|_| Job {
                    state: State::New,
                    running: 0,
                    size: None,
                    started: false,
                })
                .collect(),
            budget,
            threshold,
            connections,
            walk,
            end: jobs,
            failed: None,
        }
    }

    /// Whether this bundle can still affect the result. An ordered walk keeps
    /// earlier bundles running after a failure, because one of them can make
    /// the failed bundle unnecessary. Otherwise any failure is final.
    pub fn wanted(&self, job: usize) -> bool {
        job < self.end && self.failed.is_none_or(|failed| self.walk && job < failed)
    }

    /// Whether a running task should keep reading its response.
    pub fn active(&self, task: &Task) -> bool {
        self.wanted(task.job)
            && !(matches!(task.work, Work::Span(_))
                && matches!(
                    self.jobs[task.job].state,
                    State::Parts { refused: true, .. }
                ))
    }

    fn admitted(&self) -> u64 {
        self.jobs
            .iter()
            .filter(|job| job.started)
            .filter_map(|job| job.size)
            .fold(0, u64::saturating_add)
    }

    pub fn next(&mut self) -> Step {
        let mut settled = true;
        for index in 0..self.end {
            if !self.wanted(index) {
                break;
            }
            let used = self.admitted();
            let job = &mut self.jobs[index];
            let work = match &mut job.state {
                State::New => {
                    job.state = State::Busy;
                    Some(Work::Probe)
                }
                State::Ready { ranges } if settled => {
                    let free = self.budget - used.min(self.budget);
                    let ranges = *ranges;
                    job.state = State::Busy;
                    match job.size {
                        Some(len) if len > free => Some(Work::OverBudget),
                        Some(len) if ranges && len >= self.threshold && len >= 2 => {
                            let count = len
                                .div_ceil(self.threshold)
                                .clamp(2, self.connections.max(2))
                                .min(len);
                            // Widen the product. A test threshold can divide
                            // any length, but the budget bounds real ones.
                            let cut = |n: u64| {
                                (u128::from(n) * u128::from(len) / u128::from(count)) as u64
                            };
                            let mut left: VecDeque<_> = (0..count)
                                .map(|n| Span {
                                    start: cut(n),
                                    end: cut(n + 1) - 1,
                                    total: len,
                                })
                                .collect();
                            let first = left.pop_front().map(Work::Span);
                            job.state = State::Parts {
                                left,
                                refused: false,
                            };
                            job.started = true;
                            first
                        }
                        size => {
                            job.started = true;
                            Some(Work::Stream(size.unwrap_or(free)))
                        }
                    }
                }
                State::Parts { left, refused } if !*refused => left.pop_front().map(Work::Span),
                State::Parts { .. } if job.running == 0 => {
                    job.state = State::Busy;
                    job.size.map(Work::Stream)
                }
                _ => None,
            };
            if let Some(work) = work {
                job.running += 1;
                return Step::Run(Task { job: index, work });
            }
            settled &= job.started && job.size.is_some();
        }
        if self.jobs.iter().all(|job| job.running == 0) {
            Step::Done
        } else {
            Step::Wait
        }
    }

    /// Replace a body's expected length with the one its response declares.
    /// Return false if the admitted total no longer fits the budget.
    pub fn resize(&mut self, job: usize, len: u64) -> bool {
        self.jobs[job].size = Some(len);
        self.admitted() <= self.budget
    }

    /// Record a finished task. Return whether it completed the bundle.
    pub fn finish(&mut self, task: &Task, outcome: Outcome) -> bool {
        let job = &mut self.jobs[task.job];
        job.running -= 1;
        match outcome {
            Outcome::Probed { len, ranges } => {
                job.size = len;
                job.state = State::Ready { ranges };
            }
            Outcome::Part => {
                if job.running == 0
                    && matches!(&job.state, State::Parts { left, refused: false } if left.is_empty())
                {
                    job.state = State::Complete;
                    return true;
                }
            }
            Outcome::Refused => {
                if let State::Parts { left, refused } = &mut job.state {
                    left.clear();
                    *refused = true;
                }
            }
            Outcome::Whole(len) => {
                job.size = Some(len);
                job.state = State::Complete;
                return true;
            }
            Outcome::Failed => self.fail(task.job),
            Outcome::Abandoned => {}
        }
        false
    }

    pub fn fail(&mut self, job: usize) {
        self.failed = Some(self.failed.map_or(job, |failed| failed.min(job)));
    }

    /// This bundle's prerequisites already exist locally, so later entries
    /// cannot contribute. Only an ordered walk can reach this conclusion.
    pub fn satisfied(&mut self, job: usize) {
        if self.walk {
            self.end = self.end.min(job + 1);
        }
    }

    /// The number of leading bundles to install, or the first needed failure.
    pub fn result(&self) -> Result<usize, usize> {
        match self.failed {
            Some(failed) if failed < self.end => Err(failed),
            _ => Ok(self.end),
        }
    }
}
