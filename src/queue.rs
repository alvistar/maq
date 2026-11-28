use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::config::Config;
use crate::measurement::{JobUsage, Pressure, PressureLevel};
use crate::protocol::{DaemonMessage, JobStatus, Reason, Request, State, timestamp};

pub(crate) type JobId = u64;
pub(crate) type Replies = mpsc::Sender<DaemonMessage>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    Granted,
    Running(i32),
    Orphan(i32),
}

#[derive(Clone, Copy)]
enum PressureGate {
    Unmeasured,
    Open,
    Closed { calm: Option<Calm> },
}

#[derive(Clone, Copy)]
struct Calm {
    since: SystemTime,
    observed_at: SystemTime,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Wait {
    reason: Reason,
    position: usize,
    free: u64,
}

struct Job {
    request: Request,
    memory_request: u64,
    phase: Phase,
    reply: Replies,
    waiting: Option<Wait>,
    granted_at: Option<u64>,
    usage: Option<JobUsage>,
    peak: u64,
    measurement_failed: bool,
}

impl Job {
    fn reservation(&self) -> u64 {
        if self.phase == Phase::Waiting {
            0
        } else {
            self.memory_request
                .max(self.usage.map_or(0, |usage| usage.footprint))
        }
    }

    fn wait_time(&self, now: u64) -> u64 {
        self.granted_at
            .unwrap_or(now)
            .saturating_sub(self.request.enqueued_at)
    }
}

pub(crate) struct Queue {
    config: Config,
    budget: u64,
    jobs: BTreeMap<JobId, Job>,
    last_admission: u64,
    pressure_gate: PressureGate,
}

impl Queue {
    pub(crate) fn new(config: Config, physical_ram: u64) -> Self {
        Self {
            budget: config.budget.resolve(physical_ram),
            config,
            jobs: BTreeMap::new(),
            last_admission: 0,
            pressure_gate: PressureGate::Unmeasured,
        }
    }

    pub(crate) fn request(
        &mut self,
        id: JobId,
        mut request: Request,
        reply: Replies,
        now: SystemTime,
    ) {
        request.enqueued_at = request.enqueued_at.min(timestamp(now));
        let memory_request = request.mem.unwrap_or(self.config.default_request);
        if !self.jobs.contains_key(&id)
            && reply
                .try_send(DaemonMessage::Accepted {
                    mem: memory_request,
                })
                .is_ok()
        {
            self.jobs.insert(
                id,
                Job {
                    request,
                    memory_request,
                    phase: Phase::Waiting,
                    reply,
                    waiting: None,
                    granted_at: None,
                    usage: None,
                    peak: 0,
                    measurement_failed: false,
                },
            );
        }
    }

    pub(crate) fn started(&mut self, id: JobId, pgid: i32) {
        if pgid > 1
            && let Some(job) = self.jobs.get_mut(&id)
            && job.phase == Phase::Granted
        {
            job.phase = Phase::Running(pgid);
        }
    }

    pub(crate) fn done(&mut self, id: JobId, reported_peak: u64) -> u64 {
        if self
            .jobs
            .get(&id)
            .is_some_and(|job| matches!(job.phase, Phase::Running(_)))
        {
            return self
                .jobs
                .remove(&id)
                .map_or(reported_peak, |job| job.peak.max(reported_peak));
        }
        reported_peak
    }

    pub(crate) fn disconnected(&mut self, id: JobId) {
        if let Some(job) = self.jobs.get_mut(&id) {
            match job.phase {
                Phase::Running(pgid) => job.phase = Phase::Orphan(pgid),
                Phase::Waiting | Phase::Granted => {
                    self.jobs.remove(&id);
                }
                Phase::Orphan(_) => {}
            }
        }
    }

    pub(crate) fn reap_orphans(&mut self, exists: impl Fn(i32) -> bool) {
        self.jobs
            .retain(|_, job| !matches!(job.phase, Phase::Orphan(pgid) if !exists(pgid)));
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn observe_pressure(&mut self, now: SystemTime, sample: Option<Pressure>) {
        use PressureGate::{Closed, Open, Unmeasured};
        let closed = Closed { calm: None };
        self.pressure_gate = match sample {
            Some(pressure)
                if matches!(
                    pressure.level,
                    PressureLevel::Normal | PressureLevel::Warning
                ) && pressure.ratio() >= self.config.gate_close_ratio =>
            {
                match self.pressure_gate {
                    Open | Unmeasured => Open,
                    Closed { calm } if pressure.ratio() > self.config.gate_open_ratio => {
                        // Allow scheduler jitter within the next tick. Missing an entire
                        // tick breaks the evidence that pressure stayed calm.
                        let since = calm
                            .filter(|sample| {
                                now.duration_since(sample.observed_at).is_ok_and(|age| {
                                    age.saturating_sub(self.config.tick) < self.config.tick
                                })
                            })
                            .map_or(now, |sample| sample.since);
                        if now.duration_since(since).unwrap_or_default()
                            >= self.config.gate_open_calm
                        {
                            Open
                        } else {
                            Closed {
                                calm: Some(Calm {
                                    since,
                                    observed_at: now,
                                }),
                            }
                        }
                    }
                    Closed { .. } => closed,
                }
            }
            _ => closed,
        };
    }

    pub(crate) fn jobs_to_measure(&self) -> Vec<(JobId, i32)> {
        self.jobs
            .iter()
            .filter_map(|(&id, job)| match job.phase {
                Phase::Running(pgid) | Phase::Orphan(pgid) => Some((id, pgid)),
                Phase::Waiting | Phase::Granted => None,
            })
            .collect()
    }

    pub(crate) fn record_usage(&mut self, id: JobId, usage: Option<JobUsage>) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.measurement_failed = usage.is_none();
            if let Some(usage) = usage {
                job.peak = job.peak.max(usage.footprint);
                job.usage = Some(usage);
            }
        }
    }

    pub(crate) fn admit(&mut self, now: SystemTime) {
        let now = timestamp(now).max(self.last_admission);
        self.last_admission = now;
        let remaining = self
            .jobs
            .values()
            .map(Job::reservation)
            .try_fold(self.budget, u64::checked_sub);
        let blocked = if !matches!(self.pressure_gate, PressureGate::Open) {
            Some(Reason::Pressure)
        } else if self.jobs.values().any(|job| job.measurement_failed) {
            Some(Reason::Measurement)
        } else if remaining.is_none() {
            Some(Reason::Memory)
        } else {
            None
        };
        let mut free = remaining.unwrap_or_default();
        let mut ordered: Vec<_> = self
            .jobs
            .iter_mut()
            .filter(|(_, job)| job.phase == Phase::Waiting)
            .collect();
        ordered.sort_unstable_by_key(|(id, job)| {
            (!job.request.at_head, job.request.enqueued_at, **id)
        });

        let mut waiting = Vec::new();
        let mut head_blocks = false;
        for (&id, job) in ordered {
            if blocked.is_none()
                && !head_blocks
                && job.memory_request <= free
                && job
                    .reply
                    .try_send(DaemonMessage::Grant {
                        id,
                        nice: self.config.nice,
                    })
                    .is_ok()
            {
                // A successful send and its reservation happen in the same owner turn.
                job.phase = Phase::Granted;
                free -= job.reservation();
                job.granted_at = Some(now);
                continue;
            }
            if waiting.is_empty() {
                head_blocks =
                    Duration::from_millis(job.wait_time(now)) >= self.config.head_pass_limit;
            }
            waiting.push(job);
        }
        for (index, job) in waiting.into_iter().enumerate() {
            let reason = blocked.unwrap_or(if head_blocks && index > 0 {
                Reason::Head
            } else {
                Reason::Memory
            });
            let next = Wait {
                reason,
                position: index + 1,
                free,
            };
            if job.waiting != Some(next)
                && job
                    .reply
                    .try_send(DaemonMessage::State {
                        state: State::Waiting,
                        reason,
                        position: next.position,
                        need: job.memory_request,
                        free,
                    })
                    .is_ok()
            {
                job.waiting = Some(next);
            }
        }
    }

    pub(crate) fn status(&self, now: SystemTime) -> Vec<JobStatus> {
        let now = timestamp(now);
        let mut jobs: Vec<_> = self.jobs.iter().collect();
        jobs.sort_unstable_by_key(|(id, job)| {
            (
                matches!(job.phase, Phase::Waiting | Phase::Granted),
                !job.request.at_head,
                job.request.enqueued_at,
                **id,
            )
        });
        jobs.into_iter()
            .map(|(&id, job)| {
                let usage = job.usage.filter(|_| !job.measurement_failed);
                JobStatus {
                    id,
                    state: match job.phase {
                        Phase::Waiting | Phase::Granted => State::Waiting,
                        Phase::Running(_) => State::Running,
                        Phase::Orphan(_) => State::Orphan,
                    },
                    request: job.memory_request,
                    reservation: job.reservation(),
                    footprint: usage.map(|usage| usage.footprint),
                    wait_time: job.wait_time(now),
                    attempt: job.request.attempt,
                    cwd: job.request.cwd.clone(),
                    command: job.request.argv.clone(),
                    cpu_seconds: usage.map(|usage| usage.cpu_seconds),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Budget;
    use std::time::UNIX_EPOCH;

    fn pressure(noncompressed_pages: u64, level: PressureLevel) -> Pressure {
        Pressure {
            noncompressed_pages,
            compressor_pages: 100,
            level,
        }
    }

    fn request(
        queue: &mut Queue,
        id: JobId,
        bytes: u64,
        now: SystemTime,
    ) -> mpsc::Receiver<DaemonMessage> {
        let (reply, mut messages) = mpsc::channel(8);
        queue.request(
            id,
            Request {
                mem: Some(bytes),
                enqueued_at: timestamp(now),
                cwd: String::new(),
                argv: vec![String::from("/usr/bin/true")],
                attempt: 1,
                at_head: false,
            },
            reply,
            now,
        );
        assert!(matches!(messages.try_recv(), Ok(DaemonMessage::Accepted { mem }) if mem == bytes));
        messages
    }

    #[test]
    fn pressure_gate_requires_continuous_calm_even_after_the_level_drops() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::default(), 100);
        let mut job = request(&mut queue, 1, 1, start);

        let samples = [
            (0, Some(pressure(99, PressureLevel::Normal))),
            (1, Some(pressure(126, PressureLevel::Warning))),
            (11, Some(pressure(126, PressureLevel::Warning))),
        ]
        .into_iter()
        .chain((12..=39).map(|seconds| {
            let reading = match seconds {
                14 => Some(pressure(125, PressureLevel::Normal)),
                22 => Some(pressure(126, PressureLevel::Critical)),
                28 => Some(pressure(126, PressureLevel::Unknown)),
                29 => None,
                _ => Some(pressure(126, PressureLevel::Warning)),
            };
            (seconds, reading)
        }));
        for (seconds, reading) in samples {
            let now = start + Duration::from_secs(seconds);
            queue.observe_pressure(now, reading);
            queue.admit(now);
            while let Ok(message) = job.try_recv() {
                assert!(
                    matches!(message, DaemonMessage::State { .. }),
                    "{message:?}"
                );
            }
        }

        let now = start + Duration::from_secs(40);
        queue.observe_pressure(now, Some(pressure(126, PressureLevel::Warning)));
        queue.admit(now);
        assert!(matches!(
            job.try_recv(),
            Ok(DaemonMessage::Grant { id: 1, .. })
        ));
    }

    #[test]
    fn queue_samples_only_started_jobs_and_admits_using_their_latest_footprint() {
        let sample = |queue: &mut Queue, reading: Option<u64>| {
            let jobs = queue.jobs_to_measure();
            assert_eq!(jobs, [(1, 123)]);
            queue.record_usage(
                jobs[0].0,
                reading.map(|footprint| JobUsage {
                    footprint,
                    cpu_seconds: 1.5,
                }),
            );
        };

        let now = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(
            Config {
                budget: Budget::Bytes(10),
                ..Config::default()
            },
            0,
        );
        queue.observe_pressure(now, Some(pressure(200, PressureLevel::Normal)));
        let mut running = request(&mut queue, 1, 3, now);
        let mut granted = request(&mut queue, 2, 1, now);
        queue.admit(now);
        assert!(matches!(
            running.try_recv(),
            Ok(DaemonMessage::Grant { .. })
        ));
        assert!(matches!(
            granted.try_recv(),
            Ok(DaemonMessage::Grant { .. })
        ));
        queue.started(1, 123);
        let mut waiting = request(&mut queue, 3, 4, now);
        let mut zero = request(&mut queue, 4, 0, now);

        sample(&mut queue, Some(11));
        queue.admit(now);
        assert!(matches!(
            waiting.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Memory,
                free: 0,
                ..
            })
        ));
        assert!(matches!(
            zero.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Memory,
                free: 0,
                ..
            })
        ));
        let snapshot = queue.status(now);
        assert_eq!(snapshot[0].reservation, 11);
        assert_eq!(snapshot[0].footprint, Some(11));
        assert_eq!(snapshot[0].cpu_seconds, Some(1.5));
        assert_eq!(snapshot[1].reservation, 1);
        assert_eq!(snapshot[2].reservation, 0);

        sample(&mut queue, None);
        queue.admit(now);
        assert!(matches!(
            waiting.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Measurement,
                ..
            })
        ));
        assert!(matches!(
            zero.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Measurement,
                ..
            })
        ));
        let snapshot = queue.status(now);
        assert_eq!(snapshot[0].reservation, 11);
        assert_eq!(snapshot[0].footprint, None);
        assert_eq!(snapshot[0].cpu_seconds, None);

        queue.disconnected(1);
        sample(&mut queue, Some(2));
        queue.admit(now);
        assert!(matches!(
            waiting.try_recv(),
            Ok(DaemonMessage::Grant { id: 3, .. })
        ));
        assert_eq!(queue.status(now)[0].reservation, 3);
    }

    #[test]
    fn head_allows_passing_before_t_and_blocks_at_t_until_it_fits() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(
            Config {
                budget: Budget::Bytes(10),
                head_pass_limit: Duration::from_millis(20),
                ..Config::default()
            },
            0,
        );
        let mut running = request(&mut queue, 1, 8, start);
        queue.observe_pressure(start, Some(pressure(200, PressureLevel::Normal)));
        queue.admit(start);
        assert!(matches!(
            running.try_recv(),
            Ok(DaemonMessage::Grant { id: 1, .. })
        ));
        queue.started(1, 100);
        let mut head = request(&mut queue, 2, 6, start);

        let before = start + Duration::from_millis(19);
        let mut early = request(&mut queue, 3, 1, before);
        queue.admit(before);
        assert!(matches!(
            early.try_recv(),
            Ok(DaemonMessage::Grant { id: 3, .. })
        ));
        assert!(matches!(
            head.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Memory,
                free: 1,
                ..
            })
        ));

        let limit = start + Duration::from_millis(20);
        let mut late = request(&mut queue, 4, 1, limit);
        queue.admit(limit);
        assert!(matches!(
            late.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Head,
                ..
            })
        ));
        assert_eq!(
            queue
                .status(limit)
                .iter()
                .map(|job| job.reservation)
                .sum::<u64>(),
            9
        );

        queue.admit(start + Duration::from_millis(18));
        assert!(
            late.try_recv().is_err(),
            "passing reopened after a backward clock correction"
        );

        queue.done(1, 0);
        queue.admit(limit);
        assert!(matches!(
            head.try_recv(),
            Ok(DaemonMessage::Grant { id: 2, .. })
        ));
        assert!(matches!(
            late.try_recv(),
            Ok(DaemonMessage::Grant { id: 4, .. })
        ));
        assert_eq!(
            queue
                .status(limit)
                .iter()
                .map(|job| job.reservation)
                .sum::<u64>(),
            8
        );
    }

    #[test]
    fn completion_keeps_the_measured_peak_after_the_footprint_falls() {
        let now = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::default(), 100);
        queue.observe_pressure(now, Some(pressure(200, PressureLevel::Normal)));
        let mut job = request(&mut queue, 1, 4, now);
        queue.admit(now);
        assert!(matches!(job.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.started(1, 123);
        for footprint in [12, 6] {
            queue.record_usage(
                1,
                Some(JobUsage {
                    footprint,
                    cpu_seconds: 0.0,
                }),
            );
        }
        assert_eq!(queue.status(now)[0].reservation, 6);
        assert_eq!(queue.done(1, 8), 12);
        assert!(queue.status(now).is_empty());
    }
}
