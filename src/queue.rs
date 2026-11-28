use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::config::Config;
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
}

impl Job {
    fn reservation(&self) -> u64 {
        if self.phase == Phase::Waiting {
            0
        } else {
            self.memory_request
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
}

impl Queue {
    pub(crate) fn new(config: Config, physical_ram: u64) -> Self {
        Self {
            budget: config.budget.resolve(physical_ram),
            config,
            jobs: BTreeMap::new(),
            last_admission: 0,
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

    pub(crate) fn done(&mut self, id: JobId) {
        if self
            .jobs
            .get(&id)
            .is_some_and(|job| matches!(job.phase, Phase::Running(_)))
        {
            self.jobs.remove(&id);
        }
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

    pub(crate) fn admit(&mut self, now: SystemTime) {
        let now = timestamp(now).max(self.last_admission);
        self.last_admission = now;
        let mut free = self
            .budget
            .saturating_sub(self.jobs.values().map(Job::reservation).sum());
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
            if !head_blocks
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
                free -= job.memory_request;
                job.phase = Phase::Granted;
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
            let reason = if head_blocks && index > 0 {
                Reason::Head
            } else {
                Reason::Memory
            };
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
            .map(|(&id, job)| JobStatus {
                id,
                state: match job.phase {
                    Phase::Waiting | Phase::Granted => State::Waiting,
                    Phase::Running(_) => State::Running,
                    Phase::Orphan(_) => State::Orphan,
                },
                request: job.memory_request,
                reservation: job.reservation(),
                footprint: None,
                wait_time: job.wait_time(now),
                attempt: job.request.attempt,
                cwd: job.request.cwd.clone(),
                command: job.request.argv.clone(),
                cpu_seconds: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Budget;
    use std::time::UNIX_EPOCH;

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

        queue.done(1);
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
}
