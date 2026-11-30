use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::config::Config;
use crate::ffi;
use crate::measurement::{CliffCounters, JobUsage, Pressure, PressureLevel};
use crate::protocol::{
    DaemonMessage, GroupAction, HEARTBEAT, JobStatus, Reason, RecordedOrder, Redeclaration,
    Request, State, timestamp,
};

pub(crate) type JobId = u64;
pub(crate) type Replies = mpsc::Sender<DaemonMessage>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    Granted,
    Running(i32),
    Orphan(i32),
    Lingering(i32),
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

fn consecutive(now: SystemTime, previous: SystemTime, tick: Duration) -> bool {
    now.duration_since(previous)
        .is_ok_and(|age| age.saturating_sub(tick) < tick)
}

fn elapsed(now: SystemTime, since: SystemTime, interval: Duration) -> bool {
    now.duration_since(since).is_ok_and(|age| age >= interval)
}

#[derive(Default)]
struct Cliff {
    low_swap: Option<LowSwap>,
    near_at: Option<SystemTime>,
    last_kill: Option<SystemTime>,
    /// The job of an expired kill: its paused `maq run` may still deliver it (#7).
    held_kill: Option<JobId>,
}

struct LowSwap {
    since: SystemTime,
    observed_at: SystemTime,
    total: u64,
}

impl Cliff {
    fn observe(&mut self, now: SystemTime, sample: Option<CliffCounters>, config: &Config) {
        let Some(sample) = sample else {
            self.low_swap = None;
            self.near_at = None;
            return;
        };
        self.low_swap = (sample.swap_free_bytes < config.cliff_stuck_swap_min).then(|| {
            let since = self
                .low_swap
                .as_ref()
                .filter(|last| {
                    consecutive(now, last.observed_at, config.tick)
                        && sample.swap_total_bytes <= last.total
                })
                .map_or(now, |last| last.since);
            LowSwap {
                since,
                observed_at: now,
                total: sample.swap_total_bytes,
            }
        });
        #[expect(
            clippy::cast_precision_loss,
            reason = "the kernel supplies u32 compressor counts"
        )]
        let high = |used: u64, limit: u64| {
            limit != 0 && used as f64 / limit as f64 >= config.cliff_compressor_ratio
        };
        let near = high(sample.segments, sample.segment_limit)
            || high(sample.compressed_pages, sample.compressed_page_limit)
            || sample
                .swap_free_bytes
                .saturating_add(sample.vm_disk_free_bytes)
                < config.cliff_swap_disk_min
            || self.low_swap.as_ref().is_some_and(|low| {
                now.duration_since(low.since)
                    .is_ok_and(|age| age > config.cliff_stuck_swap_for)
            });
        self.near_at = near.then_some(now);
    }
}

#[derive(Default)]
struct Brake {
    readings: VecDeque<(SystemTime, f64)>,
    observed_since: Option<SystemTime>,
    calm_since: Option<SystemTime>,
    last_freeze: Option<SystemTime>,
    last_resume: Option<SystemTime>,
}

#[derive(Default)]
struct Controls {
    rejected: Option<(JobId, GroupAction, SystemTime)>,
    pending: Option<PendingControl>,
    serial: u64,
    /// Jobs whose connection must close (#7) and whose session channel was full at the last try.
    closing: Vec<JobId>,
}

/// Why an authorized action lost its acknowledgement.
#[derive(Clone, Copy)]
enum Abandon {
    Done,
    Disconnected,
    Expired,
    Replaced,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupControl {
    None,
    Brake,
    Cliff,
}

impl Brake {
    fn observe(&mut self, now: SystemTime, sample: Option<Pressure>, config: &Config) {
        if sample.is_none()
            || self
                .readings
                .back()
                .is_some_and(|(previous, _)| !consecutive(now, *previous, config.tick))
        {
            self.readings.clear();
            self.observed_since = None;
            self.calm_since = None;
        }
        if let Some(sample) = sample {
            let ratio = sample.ratio();
            self.observed_since.get_or_insert(now);
            while self
                .readings
                .front()
                .is_some_and(|(at, _)| elapsed(now, *at, config.freeze_avg_window))
            {
                self.readings.pop_front();
            }
            self.readings.push_back((now, ratio));
            if ratio > config.gate_open_ratio
                && matches!(sample.level, PressureLevel::Normal | PressureLevel::Warning)
            {
                self.calm_since.get_or_insert(now);
            } else {
                self.calm_since = None;
            }
        }
    }

    fn should_freeze(&self, now: SystemTime, config: &Config) -> bool {
        self.last_freeze
            .is_none_or(|last| elapsed(now, last, config.freeze_interval))
            && self
                .observed_since
                .is_some_and(|first| elapsed(now, first, config.freeze_avg_window))
            && self.readings.iter().map(|(_, ratio)| ratio).sum::<f64>()
                < config.freeze_ratio
                    * f64::from(u32::try_from(self.readings.len()).unwrap_or(u32::MAX))
    }
}

#[derive(Clone, Copy)]
struct Frozen {
    at: SystemTime,
    reservation: u64,
    reported_at: SystemTime,
}

#[derive(Clone, Copy)]
struct PendingControl {
    id: JobId,
    serial: u64,
    action: GroupAction,
    stage: ControlStage,
}

#[derive(Clone, Copy)]
enum ControlStage {
    Preparing {
        since: SystemTime,
        ready: bool,
    },
    Authorized {
        reservation: u64,
        authorized_at: SystemTime,
    },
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
    declared_at: u64,
    enqueue_order: RecordedOrder,
    phase: Phase,
    reply: Replies,
    waiting: Option<Wait>,
    granted_at: Option<u64>,
    started_order: Option<RecordedOrder>,
    control: GroupControl,
    exiting: bool,
    cliff_killed: bool,
    frozen: Option<Frozen>,
    resumed_at: Option<SystemTime>,
    calm: Duration,
    usage: Option<JobUsage>,
    peak: u64,
    measurement_failed: bool,
    retained_before_measurement: Option<u64>,
}

impl Job {
    fn reservation(&self) -> u64 {
        if self.phase == Phase::Waiting {
            return 0;
        }
        let current = self.frozen.map_or_else(
            || {
                self.memory_request
                    .max(self.usage.map_or(0, |usage| usage.footprint))
            },
            |frozen| frozen.reservation,
        );
        current.max(self.retained_before_measurement.unwrap_or_default())
    }

    fn running(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
            && self.started_order.is_some()
            && self.frozen.is_none()
            && !self.exiting
    }

    fn waiting_order(&self) -> (bool, u64, RecordedOrder) {
        (!self.request.at_head, self.declared_at, self.enqueue_order)
    }

    fn has_group_owner(&self) -> bool {
        matches!(self.phase, Phase::Running(_)) && self.control != GroupControl::None
    }

    fn held_by_brake(&self) -> bool {
        // A cliff victim keeps the frozen reservation until its group has exited.
        self.frozen.is_some() && !self.cliff_killed
    }

    fn wait_time(&self, now: u64) -> u64 {
        self.granted_at
            .unwrap_or(now)
            .saturating_sub(self.request.enqueued_at)
    }
}

/// What the daemon logs as it happens: gate changes and the outcome of each authorized action.
pub(crate) enum Notice {
    Gate {
        open: bool,
    },
    Control {
        id: JobId,
        serial: u64,
        action: GroupAction,
        attempt: u32,
        outcome: Outcome,
    },
}

pub(crate) enum Outcome {
    Applied,
    Refused,
    /// The action may or may not have reached the kernel.
    Unknown(&'static str),
}

impl std::fmt::Display for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gate { open: true } => f.write_str("gate open"),
            Self::Gate { open: false } => f.write_str("gate closed"),
            Self::Control {
                id,
                serial,
                action,
                attempt,
                outcome,
            } => {
                match action {
                    GroupAction::Freeze => write!(f, "freeze job {id} serial {serial}")?,
                    GroupAction::Resume => write!(f, "resume job {id} serial {serial}")?,
                    GroupAction::CliffKill => {
                        write!(f, "cliff kill job {id} serial {serial} attempt {attempt}")?;
                    }
                }
                match outcome {
                    Outcome::Applied => f.write_str(": applied"),
                    Outcome::Refused => f.write_str(": refused by the kernel"),
                    Outcome::Unknown(why) => write!(f, ": outcome unknown ({why})"),
                }
            }
        }
    }
}

pub(crate) struct Queue {
    config: Config,
    budget: u64,
    jobs: BTreeMap<JobId, Job>,
    last_admission: u64,
    pressure_gate: PressureGate,
    /// Consecutive nc/c samples within `gate_close_window`; their average closes the gate.
    gate_readings: VecDeque<(SystemTime, f64)>,
    started_count: u64,
    epoch: u64,
    recovery_started: Option<SystemTime>,
    brake: Brake,
    cliff: Cliff,
    controls: Controls,
    notices: Vec<Notice>,
}

impl Queue {
    pub(crate) fn new(config: Config, physical_ram: u64) -> Self {
        Self {
            budget: config.budget.resolve(physical_ram),
            config,
            jobs: BTreeMap::new(),
            last_admission: 0,
            pressure_gate: PressureGate::Unmeasured,
            gate_readings: VecDeque::new(),
            started_count: 0,
            epoch: 0,
            recovery_started: None,
            brake: Brake::default(),
            cliff: Cliff::default(),
            controls: Controls::default(),
            notices: Vec::new(),
        }
    }

    pub(crate) fn start_recovery(&mut self, now: SystemTime, epoch: u64) {
        self.recovery_started = Some(now);
        self.epoch = epoch;
    }

    pub(crate) fn request(&mut self, id: JobId, request: Request, reply: Replies, now: SystemTime) {
        self.register(id, request, reply, now, false, None);
    }

    fn register(
        &mut self,
        id: JobId,
        mut request: Request,
        reply: Replies,
        now: SystemTime,
        redeclared: bool,
        enqueue_order: Option<RecordedOrder>,
    ) {
        let (memory_request, previous_peak) =
            match (self.jobs.get(&id), request.previous_peak.take()) {
                (None, None) => (request.mem.unwrap_or(self.config.default_request), None),
                (Some(job), Some(peak))
                    if matches!(job.phase, Phase::Running(_))
                        && job.cliff_killed
                        && request.at_head
                        && request.attempt <= self.config.max_attempts
                        && job.request.attempt.checked_add(1) == Some(request.attempt) =>
                {
                    (job.memory_request, Some(job.peak.max(peak)))
                }
                (None, Some(peak)) if redeclared && request.at_head && request.attempt > 1 => (
                    request.mem.unwrap_or(self.config.default_request),
                    Some(peak),
                ),
                (_, Some(_)) => {
                    let _ = reply.try_send(DaemonMessage::Refused {
                        message: String::from("invalid cliff retry request"),
                    });
                    return;
                }
                (Some(_), None) => return,
            };
        let previous = self.jobs.get(&id);
        let enqueue_order = previous
            .map(|job| job.enqueue_order)
            .or(enqueue_order)
            .unwrap_or(RecordedOrder {
                epoch: self.epoch,
                index: id,
            });
        let declared_at = previous.map_or(request.enqueued_at, |job| job.declared_at);
        if reply
            .try_send(DaemonMessage::Accepted {
                mem: memory_request,
                enqueue_order: Some(enqueue_order),
                previous_peak,
            })
            .is_err()
        {
            return;
        }
        if let Some(previous) = self.jobs.remove(&id) {
            // Complete and requeue in one owner turn, before another job can take
            // the released reservation. The same command keeps its enqueue time.
            let attempt = request.attempt;
            request = previous.request;
            request.attempt = attempt;
            request.at_head = true;
        } else {
            request.enqueued_at = request.enqueued_at.min(timestamp(now));
        }
        if redeclared
            && let Some((&old, _)) = self.jobs.iter().find(|(_, job)| {
                job.enqueue_order == enqueue_order
                    && job.request.attempt == request.attempt
                    && matches!(job.phase, Phase::Waiting | Phase::Granted)
            })
        {
            self.jobs.remove(&old);
        }
        self.jobs.insert(
            id,
            Job {
                request,
                memory_request,
                declared_at,
                enqueue_order,
                phase: Phase::Waiting,
                reply,
                waiting: None,
                granted_at: None,
                started_order: None,
                control: GroupControl::None,
                exiting: false,
                cliff_killed: false,
                frozen: None,
                resumed_at: None,
                calm: self.config.gate_open_calm,
                usage: None,
                peak: 0,
                measurement_failed: false,
                retained_before_measurement: None,
            },
        );
    }

    pub(crate) fn started(&mut self, id: JobId, pgid: i32, control: GroupControl) {
        if pgid > 1
            && let Some(order) = self.started_count.checked_add(1)
            && let Some(job) = self.jobs.get_mut(&id)
            && job.phase == Phase::Granted
        {
            self.started_count = order;
            job.started_order = Some(RecordedOrder {
                epoch: self.epoch,
                index: order,
            });
            job.control = control;
            job.phase = Phase::Running(pgid);
        }
    }

    pub(crate) fn start_order(&self, id: JobId) -> Option<RecordedOrder> {
        self.jobs.get(&id)?.started_order
    }

    pub(crate) fn redeclare(
        &mut self,
        id: JobId,
        declaration: Redeclaration,
        reply: Replies,
        now: SystemTime,
    ) {
        let Redeclaration {
            request,
            pgid,
            started_at,
            start_order,
            enqueue_order,
            exiting,
            cliff_control,
        } = declaration;
        let invalid = self.jobs.contains_key(&id)
            || pgid.is_some_and(|pgid| pgid <= 1)
            || (pgid.is_none()
                && (started_at.is_some() || start_order.is_some() || exiting || cliff_control))
            || [start_order, enqueue_order]
                .into_iter()
                .flatten()
                .any(|order| order.index == 0 || order.epoch > self.epoch);
        if invalid {
            let _ = reply.try_send(DaemonMessage::Refused {
                message: "invalid redeclaration".into(),
            });
            return;
        }
        let Some(pgid) = pgid else {
            self.register(id, request, reply, now, true, enqueue_order);
            return;
        };
        let request_time = request.enqueued_at;
        let attempt = request.attempt;
        self.register(id, request, reply, now, true, enqueue_order);
        if !self.jobs.contains_key(&id) {
            return;
        }
        let previous = self.jobs.iter().find_map(|(&other, job)| {
            (matches!(job.phase, Phase::Running(group) | Phase::Orphan(group) if group == pgid)
                && job.request.attempt == attempt
                && enqueue_order.map_or(job.declared_at == request_time, |order| {
                    job.enqueue_order == order
                }))
            .then_some(other)
        });
        let previous = previous.and_then(|other| {
            self.abandon_control(other, now, Abandon::Replaced);
            self.jobs.remove(&other)
        });
        if let Some(job) = self.jobs.get_mut(&id) {
            let started_at = started_at.unwrap_or(request_time).min(timestamp(now));
            job.phase = Phase::Running(pgid);
            job.started_order = start_order.filter(|order| order.epoch < self.epoch);
            job.granted_at = Some(started_at);
            job.exiting = exiting;
            // A replacement daemon must measure the restored group before a new grant.
            job.measurement_failed = true;
            job.retained_before_measurement = Some(job.memory_request);
            if let Some(previous) = previous {
                job.retained_before_measurement = Some(previous.reservation());
                job.started_order = previous.started_order;
                job.granted_at = previous.granted_at;
                job.usage = previous.usage;
                job.peak = previous.peak;
                job.resumed_at = previous.resumed_at;
                job.calm = previous.calm;
            }
            // There may have been a crash before the old daemon sent its start order.
            // Reserve and measure that group, but do not risk choosing it as the oldest.
            if job.started_order.is_some() {
                job.control = if cliff_control {
                    GroupControl::Cliff
                } else {
                    GroupControl::Brake
                };
            }
        }
    }

    pub(crate) fn done(
        &mut self,
        id: JobId,
        reported_peak: u64,
        now: SystemTime,
        group_exists: impl FnOnce(i32) -> bool,
    ) -> u64 {
        match self.jobs.get(&id).map(|job| job.phase) {
            Some(Phase::Running(pgid)) => {
                self.abandon_control(id, now, Abandon::Done);
                if group_exists(pgid)
                    && let Some(job) = self.jobs.get_mut(&id)
                {
                    job.phase = Phase::Lingering(pgid);
                    job.control = GroupControl::None;
                    job.exiting = false;
                    return job.peak.max(reported_peak);
                }
                self.jobs
                    .remove(&id)
                    .map_or(reported_peak, |job| job.peak.max(reported_peak))
            }
            Some(Phase::Granted) => {
                self.jobs.remove(&id);
                reported_peak
            }
            _ => reported_peak,
        }
    }

    pub(crate) fn disconnected(&mut self, id: JobId, now: SystemTime) {
        self.drop_client(id, now, Abandon::Disconnected);
    }

    fn drop_client(&mut self, id: JobId, now: SystemTime, why: Abandon) {
        self.abandon_control(id, now, why);
        if let Some(job) = self.jobs.get_mut(&id) {
            match job.phase {
                Phase::Running(pgid) => {
                    job.phase = Phase::Orphan(pgid);
                    job.control = GroupControl::None;
                    job.exiting = false;
                }
                Phase::Waiting | Phase::Granted => {
                    self.jobs.remove(&id);
                }
                Phase::Orphan(_) | Phase::Lingering(_) => {}
            }
        }
    }

    pub(crate) fn exiting(&mut self, id: JobId) {
        if let Some(job) = self.jobs.get_mut(&id)
            && matches!(job.phase, Phase::Running(_))
        {
            job.exiting = true;
            let _ = job.reply.try_send(DaemonMessage::ExitAcknowledged);
        }
    }

    pub(crate) fn exit_thawed(&mut self, id: JobId) {
        if let Some(job) = self.jobs.get_mut(&id)
            && matches!(job.phase, Phase::Running(_))
            && job.exiting
        {
            job.frozen = None;
        }
    }

    pub(crate) fn oldest_running_job(&self) -> Option<JobId> {
        self.oldest_running_job_matching(|_| true)
    }

    fn oldest_running_job_matching(&self, matches: impl Fn(&Job) -> bool) -> Option<JobId> {
        self.jobs
            .iter()
            .filter(|(_, job)| job.running() && matches(job))
            .min_by_key(|(_, job)| job.started_order)
            .map(|(&id, _)| id)
    }

    fn freeze_target(&self) -> Option<JobId> {
        let oldest = self.oldest_running_job()?;
        self.jobs
            .iter()
            .filter(|(id, job)| {
                **id != oldest
                    && job.running()
                    && job.control != GroupControl::None
                    && job.retained_before_measurement.is_none()
            })
            .max_by_key(|(_, job)| job.started_order)
            .map(|(&id, _)| id)
    }

    fn cliff_target(&self) -> Option<JobId> {
        let oldest = self.oldest_running_job_matching(Job::has_group_owner);
        self.jobs
            .iter()
            .filter(|(id, job)| {
                job.has_group_owner()
                    && job.control == GroupControl::Cliff
                    && !job.exiting
                    && (1..=self.config.max_attempts).contains(&job.request.attempt)
                    && (job.frozen.is_some() || (job.running() && Some(**id) != oldest))
            })
            .max_by_key(|(_, job)| (job.frozen.is_some(), job.started_order))
            .map(|(&id, _)| id)
    }

    fn resume_target(&self, now: SystemTime, emergency: bool) -> Option<JobId> {
        let (id, job, frozen) = self
            .jobs
            .iter()
            .filter(|(_, job)| job.control != GroupControl::None && !job.exiting)
            .filter_map(|(&id, job)| job.frozen.map(|frozen| (id, job, frozen)))
            .min_by_key(|(_, job, _)| job.started_order)?;
        if emergency {
            return Some(id);
        }
        let calm_since = self.brake.calm_since?;
        if self
            .brake
            .last_resume
            .is_some_and(|last| !elapsed(now, last, self.config.resume_interval))
        {
            return None;
        }
        elapsed(now, calm_since.max(frozen.at), job.calm).then_some(id)
    }

    fn desired_control(&self, now: SystemTime) -> Option<(JobId, GroupAction)> {
        if self
            .cliff
            .near_at
            .is_some_and(|at| consecutive(now, at, self.config.tick))
            && self
                .cliff
                .last_kill
                .is_none_or(|at| elapsed(now, at, self.config.cliff_kill_interval))
            && self.cliff.held_kill.is_none()
            && let Some(id) = self.cliff_target()
        {
            return Some((id, GroupAction::CliffKill));
        }
        if self.oldest_running_job().is_none() {
            return self
                .resume_target(now, true)
                .map(|id| (id, GroupAction::Resume));
        }
        if !self
            .brake
            .readings
            .back()
            .is_some_and(|(at, _)| consecutive(now, *at, self.config.tick))
        {
            return None;
        }
        if self.brake.should_freeze(now, &self.config)
            && let Some(id) = self.freeze_target()
        {
            return Some((id, GroupAction::Freeze));
        }
        self.resume_target(now, false)
            .map(|id| (id, GroupAction::Resume))
    }

    pub(crate) fn advance_control(&mut self, now: SystemTime) {
        let jobs = &self.jobs;
        self.controls.closing.retain(|id| {
            jobs.get(id)
                .is_some_and(|job| job.reply.try_send(DaemonMessage::Close).is_err())
        });
        if let Some(id) = self.cliff.held_kill
            && !self.jobs.contains_key(&id)
        {
            // Its owner redeclared or its group is gone, so the old kill can no longer land.
            // That observation restarts the kill interval (models/control.qnt, KILL_HOLD).
            self.cliff.held_kill = None;
            self.cliff.last_kill = Some(now);
        }
        if let Some(pending) = self.controls.pending
            && let ControlStage::Authorized { authorized_at, .. } = pending.stage
        {
            if !elapsed(now, authorized_at, self.config.tick) {
                return;
            }
            self.expire_control(pending, now);
        }
        let desired = self.desired_control(now);
        if let Some(pending) = self.controls.pending {
            let ControlStage::Preparing { since, ready } = pending.stage else {
                return;
            };
            if desired == Some((pending.id, pending.action))
                && !elapsed(now, since, self.config.tick)
            {
                if ready {
                    self.authorize_control(pending, now);
                }
                return;
            }
            // A prepare frame never signals. Late readiness for it is harmless.
            self.controls.pending = None;
        }
        if let Some((id, action)) = desired
            && !self
                .controls
                .rejected
                .is_some_and(|(rejected_id, rejected_action, at)| {
                    id == rejected_id
                        && action == rejected_action
                        && !elapsed(now, at, self.config.tick)
                })
        {
            self.prepare_control(id, action, now);
        }
    }

    fn prepare_control(&mut self, id: JobId, action: GroupAction, now: SystemTime) {
        let Some(job) = self
            .jobs
            .get(&id)
            .filter(|job| job.control != GroupControl::None && !job.exiting)
        else {
            return;
        };
        if self.controls.pending.is_some() {
            return;
        }
        let Some(serial) = self.controls.serial.checked_add(1) else {
            return;
        };
        if job
            .reply
            .try_send(DaemonMessage::PrepareGroup { serial })
            .is_ok()
        {
            self.controls.serial = serial;
            self.controls.pending = Some(PendingControl {
                id,
                serial,
                action,
                stage: ControlStage::Preparing {
                    since: now,
                    ready: false,
                },
            });
        }
    }

    pub(crate) fn group_ready(&mut self, id: JobId, serial: u64) {
        if let Some(pending) = &mut self.controls.pending
            && pending.id == id
            && pending.serial == serial
            && let ControlStage::Preparing { ready, .. } = &mut pending.stage
        {
            *ready = true;
        }
    }

    fn authorize_control(&mut self, mut pending: PendingControl, now: SystemTime) {
        let job = &self.jobs[&pending.id];
        let tick = u64::try_from(self.config.tick.as_nanos()).unwrap_or(u64::MAX);
        let expires = ffi::shared_clock().map(|clock| clock.saturating_add(tick));
        let message = if pending.action == GroupAction::CliffKill {
            DaemonMessage::CliffKill {
                serial: pending.serial,
                attempt: job.request.attempt,
                max_attempts: self.config.max_attempts,
                expires,
            }
        } else {
            DaemonMessage::ControlGroup {
                serial: pending.serial,
                action: pending.action,
                expires,
            }
        };
        if job.reply.try_send(message).is_ok() {
            pending.stage = ControlStage::Authorized {
                reservation: job.reservation(),
                authorized_at: now,
            };
            self.controls.pending = Some(pending);
        }
    }

    // One tick without an acknowledgement: the client is paused with its socket open. Drop
    // its connection and keep what the action may have done, as for a lost client (#7).
    fn expire_control(&mut self, pending: PendingControl, now: SystemTime) {
        if pending.action == GroupAction::CliffKill {
            self.cliff.held_kill = Some(pending.id);
        }
        if let Some(job) = self.jobs.get(&pending.id)
            && job.reply.try_send(DaemonMessage::Close).is_err()
        {
            // A full channel is retried on every later pass until the session takes it.
            self.controls.closing.push(pending.id);
        }
        self.drop_client(pending.id, now, Abandon::Expired);
    }

    pub(crate) fn group_controlled(
        &mut self,
        id: JobId,
        serial: u64,
        applied: bool,
        now: SystemTime,
    ) {
        let Some(control) = self
            .controls
            .pending
            .filter(|pending| pending.id == id && pending.serial == serial)
        else {
            return;
        };
        let ControlStage::Authorized { reservation, .. } = control.stage else {
            return;
        };
        self.controls.pending = None;
        if control.action == GroupAction::CliffKill {
            self.cliff.last_kill = Some(now);
        }
        self.notice_control(
            control,
            if applied {
                Outcome::Applied
            } else {
                Outcome::Refused
            },
        );
        if applied {
            self.record_control(control, reservation, now);
        } else {
            // A signal denied by the kernel must not create a busy read/send loop.
            self.controls.rejected = Some((id, control.action, now));
        }
    }

    fn abandon_control(&mut self, id: JobId, now: SystemTime, why: Abandon) {
        let Some(control) = self.controls.pending.take_if(|pending| pending.id == id) else {
            return;
        };
        let ControlStage::Authorized { reservation, .. } = control.stage else {
            return;
        };
        let disconnected = !matches!(why, Abandon::Done);
        self.notice_control(
            control,
            Outcome::Unknown(match why {
                Abandon::Done => "job finished",
                Abandon::Disconnected => "client disconnected",
                Abandon::Expired => "authorization expired",
                Abandon::Replaced => "owner redeclared",
            }),
        );
        // An unacknowledged action may already have reached the kernel. Use
        // this later observation for its interval and preserve a possible stop.
        match control.action {
            GroupAction::Freeze if disconnected => self.record_control(control, reservation, now),
            GroupAction::Freeze => self.brake.last_freeze = Some(now),
            GroupAction::Resume => self.brake.last_resume = Some(now),
            GroupAction::CliffKill => self.cliff.last_kill = Some(now),
        }
    }

    fn record_control(&mut self, control: PendingControl, reservation: u64, now: SystemTime) {
        let job = self
            .jobs
            .get_mut(&control.id)
            .expect("pending control belongs to a job");
        match control.action {
            GroupAction::Freeze => {
                self.brake.last_freeze = Some(now);
                job.frozen = Some(Frozen {
                    at: now,
                    reservation,
                    reported_at: now,
                });
                job.calm = if job
                    .resumed_at
                    .is_some_and(|last| !elapsed(now, last, self.config.damping_window))
                {
                    job.calm.saturating_mul(2).min(self.config.damping_max_calm)
                } else {
                    self.config.gate_open_calm
                };
            }
            GroupAction::Resume => {
                self.brake.last_resume = Some(now);
                job.frozen = None;
                job.resumed_at = Some(now);
            }
            GroupAction::CliffKill => {
                job.exiting = true;
                job.cliff_killed = true;
            }
        }
    }

    pub(crate) fn report_frozen(&mut self, now: SystemTime) {
        if !self.jobs.values().any(|job| {
            job.control != GroupControl::None
                && job
                    .frozen
                    .is_some_and(|frozen| elapsed(now, frozen.reported_at, HEARTBEAT))
        }) {
            return;
        }
        let mut frozen_jobs: Vec<_> = self
            .jobs
            .values_mut()
            .filter(|job| job.control != GroupControl::None && !job.exiting)
            .filter_map(|job| Some((job.started_order, &job.reply, job.frozen.as_mut()?)))
            .collect();
        frozen_jobs.sort_unstable_by_key(|(order, ..)| *order);
        for (index, (_, reply, frozen)) in frozen_jobs.into_iter().enumerate() {
            if elapsed(now, frozen.reported_at, HEARTBEAT)
                && reply
                    .try_send(DaemonMessage::FrozenHeartbeat {
                        elapsed: now.duration_since(frozen.at).unwrap_or_default().as_secs(),
                        position: index + 1,
                    })
                    .is_ok()
            {
                frozen.reported_at = now;
            }
        }
    }

    pub(crate) fn reap_orphans(&mut self, exists: impl Fn(i32) -> bool) {
        self.jobs
            .retain(|_, job| !matches!(job.phase, Phase::Orphan(pgid) | Phase::Lingering(pgid) if !exists(pgid)));
    }

    /// The notices since the last call, oldest first.
    pub(crate) fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    fn notice_control(&mut self, control: PendingControl, outcome: Outcome) {
        let attempt = self
            .jobs
            .get(&control.id)
            .map_or(0, |job| job.request.attempt);
        self.notices.push(Notice::Control {
            id: control.id,
            serial: control.serial,
            action: control.action,
            attempt,
            outcome,
        });
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn observe_pressure(&mut self, now: SystemTime, sample: Option<Pressure>) {
        use PressureGate::{Closed, Open, Unmeasured};
        let closed = Closed { calm: None };
        let was_open = matches!(self.pressure_gate, Open);
        let gap = self
            .gate_readings
            .back()
            .is_some_and(|(previous, _)| !consecutive(now, *previous, self.config.tick));
        if sample.is_none() || gap {
            self.gate_readings.clear();
        }
        if let Some(pressure) = sample {
            while self
                .gate_readings
                .front()
                .is_some_and(|(at, _)| elapsed(now, *at, self.config.gate_close_window))
            {
                self.gate_readings.pop_front();
            }
            self.gate_readings.push_back((now, pressure.ratio()));
        }
        let average = self
            .gate_readings
            .iter()
            .map(|(_, ratio)| ratio)
            .sum::<f64>()
            / f64::from(u32::try_from(self.gate_readings.len().max(1)).unwrap_or(u32::MAX));
        self.pressure_gate = match sample {
            Some(pressure)
                if matches!(
                    pressure.level,
                    PressureLevel::Normal | PressureLevel::Warning
                ) && average >= self.config.gate_close_ratio =>
            {
                match self.pressure_gate {
                    Open | Unmeasured => Open,
                    Closed { calm } if pressure.ratio() > self.config.gate_open_ratio => {
                        // Allow scheduler jitter within the next tick. Missing an entire
                        // tick breaks the evidence that pressure stayed calm.
                        let since = calm
                            .filter(|sample| consecutive(now, sample.observed_at, self.config.tick))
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
        let open = matches!(self.pressure_gate, Open);
        if open != was_open {
            self.notices.push(Notice::Gate { open });
        }
        self.brake.observe(now, sample, &self.config);
    }

    pub(crate) fn observe_cliff(&mut self, now: SystemTime, sample: Option<CliffCounters>) {
        self.cliff.observe(now, sample, &self.config);
    }

    pub(crate) fn cliff_near(&self) -> bool {
        self.cliff.near_at.is_some()
    }

    pub(crate) fn has_frozen_job(&self) -> bool {
        self.jobs.values().any(|job| job.frozen.is_some())
    }

    pub(crate) fn cliff_has_no_victim(&self) -> bool {
        self.cliff.near_at.is_some() && self.cliff_target().is_none()
    }

    pub(crate) fn jobs_to_measure(&self) -> Vec<(JobId, i32)> {
        self.jobs
            .iter()
            .filter_map(|(&id, job)| match job.phase {
                Phase::Running(pgid) | Phase::Orphan(pgid) | Phase::Lingering(pgid) => {
                    Some((id, pgid))
                }
                Phase::Waiting | Phase::Granted => None,
            })
            .collect()
    }

    pub(crate) fn record_usage(&mut self, id: JobId, usage: Option<JobUsage>) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.measurement_failed = usage.is_none();
            if let Some(usage) = usage {
                job.retained_before_measurement = None;
                job.peak = job.peak.max(usage.footprint);
                job.usage = Some(usage);
                if let Some(pending) = self.controls.pending.as_mut()
                    && pending.id == id
                    && pending.action == GroupAction::Freeze
                    && let ControlStage::Authorized { reservation, .. } = &mut pending.stage
                {
                    // Samples can arrive after dispatch and before signal delivery.
                    // A smaller post-stop sample must not discard that reservation.
                    *reservation = (*reservation).max(job.reservation());
                }
            }
        }
    }

    pub(crate) fn admit(&mut self, now: SystemTime) {
        let recovering = self
            .recovery_started
            .is_some_and(|started| !elapsed(now, started, self.config.restart_wait));
        let now = timestamp(now).max(self.last_admission);
        self.last_admission = now;
        let remaining = self
            .jobs
            .values()
            .map(Job::reservation)
            .try_fold(self.budget, u64::checked_sub);
        let blocked = if recovering {
            Some(Reason::Restart)
        } else if !matches!(self.pressure_gate, PressureGate::Open) {
            Some(Reason::Pressure)
        } else if self
            .controls
            .pending
            .is_some_and(|pending| pending.action != GroupAction::CliffKill)
            || self
                .jobs
                .values()
                .any(|job| job.control != GroupControl::None && job.held_by_brake())
        {
            Some(Reason::Brake)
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
        ordered.sort_unstable_by_key(|(id, job)| (job.waiting_order(), **id));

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
                job.waiting_order(),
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
                        Phase::Running(_) if job.held_by_brake() => State::Frozen,
                        Phase::Running(_) => State::Running,
                        Phase::Orphan(_) => State::Orphan,
                        Phase::Lingering(_) => State::Lingering,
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
        request_attempt(queue, id, bytes, now, 1)
    }

    fn queue_request(now: SystemTime) -> Request {
        Request {
            mem: Some(1),
            enqueued_at: timestamp(now),
            cwd: std::ffi::OsStr::new("/").into(),
            argv: vec![std::ffi::OsStr::new("/usr/bin/true").into()],
            attempt: 1,
            at_head: false,
            previous_peak: None,
        }
    }

    fn request_attempt(
        queue: &mut Queue,
        id: JobId,
        bytes: u64,
        now: SystemTime,
        attempt: u32,
    ) -> mpsc::Receiver<DaemonMessage> {
        let (reply, mut messages) = mpsc::channel(8);
        queue.request(
            id,
            Request {
                mem: Some(bytes),
                enqueued_at: timestamp(now),
                cwd: std::ffi::OsStr::new("/").into(),
                argv: vec![std::ffi::OsStr::new("/usr/bin/true").into()],
                attempt,
                at_head: false,
                previous_peak: None,
            },
            reply,
            now,
        );
        assert!(
            matches!(messages.try_recv(), Ok(DaemonMessage::Accepted { mem, previous_peak: None, .. }) if mem == bytes)
        );
        messages
    }

    fn running_declaration(pgid: i32, enqueued_at: u64, index: u64) -> Redeclaration {
        serde_json::from_value(serde_json::json!({
            "mem":1,"enqueued_at":enqueued_at,"cwd":"/","argv":["test"],"attempt":1,"at_head":false,
            "pgid":pgid,"started_at":10,"start_order":{"epoch":1,"index":index}
        }))
        .expect("running declaration")
    }

    #[test]
    fn same_daemon_reconnect_replaces_a_record_with_a_clamped_enqueue_time() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        queue.start_recovery(now, 2);
        let mut declaration = running_declaration(201, 10000, 1);
        let (reply, mut responses) = mpsc::channel(8);
        queue.request(1, declaration.request.clone(), reply, now);
        assert!(matches!(
            responses.try_recv(),
            Ok(DaemonMessage::Accepted { .. })
        ));
        queue.admit(now + Duration::from_secs(5));
        assert!(matches!(
            responses.try_recv(),
            Ok(DaemonMessage::Grant { .. })
        ));
        queue.started(1, 201, GroupControl::Brake);
        declaration.start_order = queue.start_order(1);
        queue.disconnected(1, now);
        let (reply, _messages) = mpsc::channel(8);
        queue.redeclare(2, declaration, reply, now);
        let jobs = queue.status(now);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, State::Running);
        assert_eq!(jobs[0].reservation, 1);
    }

    #[test]
    fn the_balanced_brake_leaves_the_yellow_zone_to_admission_and_freezes_below_its_own_ratio() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::default(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let mut oldest = request(&mut queue, 1, 1, start);
        let mut newest = request(&mut queue, 2, 1, start);
        queue.admit(start);
        for client in [&mut oldest, &mut newest] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
        }
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);
        let mut frozen_at = None;
        for seconds in 0..=14 {
            let now = start + Duration::from_secs(seconds);
            let ratio = if seconds <= 10 { 90 } else { 60 };
            queue.observe_pressure(now, Some(pressure(ratio, PressureLevel::Warning)));
            queue.advance_control(now);
            assert!(oldest.try_recv().is_err(), "second {seconds}");
            if newest.try_recv().is_ok() {
                frozen_at.get_or_insert(seconds);
            }
        }
        assert_eq!(
            frozen_at,
            Some(12),
            "nc/c 0.90 only closes admission; two seconds at 0.60 freeze"
        );
    }

    #[test]
    fn the_brake_waits_for_a_restored_jobs_first_measurement_before_freezing_it() {
        let config = Config {
            freeze_avg_window: Duration::from_secs(1),
            ..Config::cautious()
        };
        let mut queue = Queue::new(config, 100);
        let now = sample(&mut queue, 0, 90);
        queue.start_recovery(now, 2);
        let (first, _oldest) = mpsc::channel(8);
        let (second, mut newest) = mpsc::channel(8);
        queue.redeclare(1, running_declaration(201, 0, 1), first, now);
        queue.redeclare(2, running_declaration(202, 0, 2), second, now);
        assert!(matches!(
            newest.try_recv(),
            Ok(DaemonMessage::Accepted { .. })
        ));
        let now = sample(&mut queue, 1, 90);
        assert!(
            newest.try_recv().is_err(),
            "no freeze before the restored reservation is measured"
        );
        queue.record_usage(
            2,
            Some(JobUsage {
                footprint: 20,
                cpu_seconds: 0.0,
            }),
        );
        queue.advance_control(now);
        assert!(matches!(
            newest.try_recv(),
            Ok(DaemonMessage::PrepareGroup { .. })
        ));
    }

    #[test]
    fn a_lingering_or_orphaned_group_cannot_displace_the_oldest_runnable_job() {
        for disconnected in [false, true] {
            let mut queue = Queue::new(Config::cautious(), 100);
            let now = sample(&mut queue, 0, 130);
            let mut detached = request(&mut queue, 1, 1, now);
            let mut owned = request(&mut queue, 2, 1, now);
            queue.admit(now);
            assert!(matches!(
                detached.try_recv(),
                Ok(DaemonMessage::Grant { .. })
            ));
            assert!(matches!(owned.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(1, 201, GroupControl::Brake);
            queue.started(2, 202, GroupControl::Brake);
            if disconnected {
                queue.disconnected(1, now);
            } else {
                queue.done(1, 0, now, |_| true);
            }
            for seconds in 1..=9 {
                sample(&mut queue, seconds, 90);
            }
            assert!(
                owned.try_recv().is_err(),
                "the sole owned runner must stay awake"
            );
        }
    }

    #[test]
    fn brake_freezes_the_newest_started_group_first_and_stops_at_the_oldest() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let mut clients = [
            request(&mut queue, 1, 1, start),
            request(&mut queue, 2, 1, start),
            request(&mut queue, 3, 1, start),
            request(&mut queue, 4, 1, start),
        ];
        queue.admit(start);
        for client in &mut clients {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
        }
        queue.started(3, 103, GroupControl::Brake);
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);
        // Job 4 has a grant but has not started a group.
        for seconds in 0..=45 {
            let now = start + Duration::from_secs(seconds);
            queue.observe_pressure(now, Some(pressure(99, PressureLevel::Warning)));
            queue.advance_control(now);
            for (index, client) in clients.iter_mut().enumerate() {
                let expected = matches!((seconds, index), (5, 1) | (25, 0));
                if expected {
                    let id = [1, 2][index];
                    let serial = control(&mut queue, id, client, GroupAction::Freeze, now);
                    queue.group_controlled(id, serial, true, now);
                } else {
                    assert!(
                        client.try_recv().is_err(),
                        "second {seconds}, client {index}"
                    );
                }
            }
        }
        assert_eq!(queue.oldest_running_job(), Some(3));
    }

    fn near_cliff() -> CliffCounters {
        CliffCounters {
            segments: 90,
            segment_limit: 100,
            compressed_pages: 5,
            compressed_page_limit: 100,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            vm_disk_free_bytes: u64::MAX,
        }
    }

    #[test]
    fn cliff_protects_the_oldest_owned_runner_and_skips_recorded_orphans() {
        let now = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(now, Some(pressure(130, PressureLevel::Normal)));
        let mut clients = [1, 2, 3, 4].map(|id| request(&mut queue, id, 1, now));
        queue.admit(now);
        for (id, client) in (1..=4).zip(&mut clients) {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(
                id,
                100 + i32::try_from(id).expect("fixture group"),
                GroupControl::Cliff,
            );
        }
        queue.disconnected(1, now);
        queue.disconnected(4, now);
        queue.observe_cliff(now, Some(near_cliff()));
        queue.advance_control(now);
        let serial = prepared(&mut clients[2]);
        queue.group_ready(3, serial);
        queue.advance_control(now);
        assert!(matches!(
            clients[2].try_recv(),
            Ok(DaemonMessage::CliffKill { .. })
        ));
        queue.group_controlled(3, serial, true, now);
        queue.done(3, 0, now, |_| false);
        let next = now + Duration::from_secs(10);
        queue.observe_cliff(next, Some(near_cliff()));
        queue.advance_control(next);
        assert!(
            queue.cliff_has_no_victim(),
            "only the oldest owned runner remains"
        );
        for client in &mut clients {
            assert!(client.try_recv().is_err());
        }
        for job in queue
            .status(next)
            .iter()
            .filter(|job| job.id == 1 || job.id == 4)
        {
            assert_eq!(job.state, State::Orphan);
            assert_eq!(job.reservation, 1);
        }
        let measured = queue.jobs_to_measure();
        assert!(measured.contains(&(1, 101)) && measured.contains(&(4, 104)));
    }

    #[test]
    fn cliff_skips_legacy_detached_unstarted_exiting_and_out_of_range_jobs() {
        let now = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(now, Some(pressure(130, PressureLevel::Normal)));
        let mut clients: Vec<_> = [
            (1, 1, GroupControl::Cliff), // oldest running
            (2, 1, GroupControl::Brake),
            (3, 1, GroupControl::None),
            (4, 1, GroupControl::Cliff), // disconnected below
            (5, 1, GroupControl::Cliff), // exiting below
            (6, 1, GroupControl::Cliff), // granted but not started
            (7, 0, GroupControl::Cliff),
            (8, 3, GroupControl::Cliff),
        ]
        .into_iter()
        .map(|(id, attempt, control)| {
            (
                id,
                control,
                request_attempt(&mut queue, id, 1, now, attempt),
            )
        })
        .collect();
        queue.admit(now);
        for (id, control, client) in &mut clients {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            if *id != 6 {
                queue.started(
                    *id,
                    100 + i32::try_from(*id).expect("fixture group"),
                    *control,
                );
            }
        }
        queue.disconnected(4, now);
        queue.exiting(5);
        assert!(matches!(
            clients[4].2.try_recv(),
            Ok(DaemonMessage::ExitAcknowledged)
        ));

        queue.observe_cliff(now, Some(near_cliff()));
        queue.advance_control(now);
        assert!(queue.cliff_has_no_victim());
        for (id, _, client) in &mut clients {
            assert!(
                client.try_recv().is_err(),
                "ineligible job {id} received cliff control"
            );
        }
    }

    #[test]
    fn cliff_prefers_newest_frozen_then_newest_running_and_spaces_kills() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let mut middle = request(&mut queue, 1, 1, start);
        let mut newest = request(&mut queue, 2, 1, start);
        let mut oldest = request(&mut queue, 3, 1, start);
        let mut runner = request_attempt(&mut queue, 4, 1, start, 2);
        queue.admit(start);
        for client in [&mut middle, &mut newest, &mut oldest, &mut runner] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
        }
        for (id, pgid) in [(3, 103), (4, 104), (1, 101), (2, 102)] {
            queue.started(id, pgid, GroupControl::Cliff);
        }

        for second in 0..=25 {
            let at = sample(&mut queue, second, 99);
            let (id, client) = match second {
                5 => (2, &mut newest),
                25 => (1, &mut middle),
                _ => continue,
            };
            let serial = control(&mut queue, id, client, GroupAction::Freeze, at);
            queue.group_controlled(id, serial, true, at);
        }

        let near = near_cliff();
        let stale_at = start + Duration::from_secs(26);
        queue.observe_cliff(stale_at, Some(near));
        queue.advance_control(stale_at);
        let stale = prepared(&mut newest);
        // A failed read between prepare and readiness invalidates the authorization.
        queue.observe_cliff(stale_at, None);
        queue.group_ready(2, stale);
        queue.advance_control(stale_at);
        assert!(newest.try_recv().is_err());

        let mut at = stale_at;
        for (id, client, attempt) in [
            (2, &mut newest, 1),
            (1, &mut middle, 1),
            (4, &mut runner, 2),
        ] {
            queue.observe_cliff(at, Some(near));
            queue.advance_control(at);
            let serial = prepared(client);
            assert_ne!(serial, stale);
            queue.group_ready(id, serial);
            queue.advance_control(at);
            assert!(matches!(
                client.try_recv(),
                Ok(DaemonMessage::CliffKill { serial: s, attempt: a, max_attempts: 2, .. })
                    if s == serial && a == attempt
            ));
            let applied = at + Duration::from_secs(1);
            queue.group_controlled(id, serial, true, applied);
            let jobs = queue.status(applied);
            let draining = jobs
                .iter()
                .find(|job| job.id == id)
                .expect("draining victim");
            assert_eq!(draining.state, State::Running);
            assert_eq!(draining.reservation, 1);
            queue.done(id, 0, applied, |_| false);
            // A late duplicate acknowledgement cannot restart the cooldown.
            queue.group_controlled(id, serial, true, applied + Duration::from_secs(5));
            for second in 1..10 {
                let next = applied + Duration::from_secs(second);
                queue.observe_cliff(next, Some(near));
                queue.advance_control(next);
                assert!(oldest.try_recv().is_err());
            }
            at = applied + Duration::from_secs(10);
        }
        queue.observe_cliff(at, Some(near));
        assert!(queue.cliff_has_no_victim(), "only the oldest remains");
        queue.advance_control(at);
        assert!(oldest.try_recv().is_err());
    }

    #[test]
    fn cliff_retry_gets_the_released_reservation_before_an_ordinary_waiter() {
        let now = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 4);
        queue.observe_pressure(now, Some(pressure(130, PressureLevel::Normal)));
        let mut oldest = request(&mut queue, 1, 1, now);
        let (replies, mut victim) = mpsc::channel(8);
        let mut retry = Request {
            mem: Some(1),
            enqueued_at: timestamp(now),
            cwd: std::ffi::OsStr::new("/").into(),
            argv: vec![std::ffi::OsStr::new("/usr/bin/true").into()],
            attempt: 1,
            at_head: false,
            previous_peak: None,
        };
        queue.request(2, retry.clone(), replies.clone(), now);
        assert!(matches!(
            victim.try_recv(),
            Ok(DaemonMessage::Accepted { .. })
        ));
        let mut waiter = request(&mut queue, 3, 1, now);
        queue.admit(now);
        for client in [&mut oldest, &mut victim] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
        }
        assert!(matches!(
            waiter.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Memory,
                ..
            })
        ));
        queue.started(1, 101, GroupControl::Cliff);
        queue.started(2, 102, GroupControl::Cliff);
        let at = now + Duration::from_secs(1);
        queue.observe_cliff(at, Some(near_cliff()));
        queue.advance_control(at);
        let serial = prepared(&mut victim);
        queue.group_ready(2, serial);
        queue.advance_control(at);
        assert!(matches!(
            victim.try_recv(),
            Ok(DaemonMessage::CliffKill { .. })
        ));
        queue.admit(at);
        let waiting = waiter.try_recv();
        queue.group_controlled(2, serial, true, at);
        retry.attempt = 2;
        retry.at_head = true;
        retry.previous_peak = Some(1);
        queue.request(2, retry.clone(), replies.clone(), at);
        queue.admit(at);
        assert!(
            waiting.is_err(),
            "the cliff changed the wait reason: {waiting:?}"
        );
        assert!(
            waiter.try_recv().is_err(),
            "ordinary waiter bypassed the retry"
        );
        assert!(matches!(
            victim.try_recv(),
            Ok(DaemonMessage::Accepted {
                previous_peak: Some(1),
                ..
            })
        ));
        assert!(matches!(victim.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.request(2, retry, replies, at);
        assert!(matches!(
            victim.try_recv(),
            Ok(DaemonMessage::Refused { .. })
        ));
        assert_eq!(
            queue
                .status(at)
                .iter()
                .find(|job| job.id == 2)
                .expect("retry")
                .attempt,
            2
        );
    }

    fn sample(queue: &mut Queue, seconds: u64, ratio: u64) -> SystemTime {
        let now = UNIX_EPOCH + Duration::from_secs(seconds + 1);
        queue.observe_pressure(now, Some(pressure(ratio, PressureLevel::Warning)));
        queue.advance_control(now);
        now
    }

    fn prepared(client: &mut mpsc::Receiver<DaemonMessage>) -> u64 {
        let DaemonMessage::PrepareGroup { serial } = client.try_recv().expect("prepare group")
        else {
            panic!("expected prepare")
        };
        serial
    }

    fn control(
        queue: &mut Queue,
        id: JobId,
        client: &mut mpsc::Receiver<DaemonMessage>,
        expected: GroupAction,
        now: SystemTime,
    ) -> u64 {
        let prepared = prepared(client);
        queue.group_ready(id, prepared);
        queue.advance_control(now);
        let DaemonMessage::ControlGroup { serial, action, .. } =
            client.try_recv().expect("brake action")
        else {
            panic!("expected {expected:?}");
        };
        assert_eq!(serial, prepared);
        assert_eq!(action, expected);
        serial
    }

    fn started_clients(
        queue: &mut Queue,
        now: SystemTime,
        control: GroupControl,
    ) -> [mpsc::Receiver<DaemonMessage>; 3] {
        let mut clients = [1, 2, 3].map(|id| request(queue, id, 1, now));
        queue.admit(now);
        for (id, client) in (1..).zip(&mut clients) {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(id, 100 + i32::try_from(id).expect("fixture group"), control);
        }
        clients
    }

    // Pressure until the brake authorizes freezing the newest job: (serial, second, authorized at).
    fn authorize_newest_freeze(
        queue: &mut Queue,
        newest: &mut mpsc::Receiver<DaemonMessage>,
    ) -> (u64, u64, SystemTime) {
        for second in 1..10 {
            let at = sample(queue, second, 60);
            if let Ok(DaemonMessage::PrepareGroup { serial }) = newest.try_recv() {
                queue.group_ready(3, serial);
                queue.advance_control(at);
                assert!(matches!(
                    newest.try_recv(),
                    Ok(DaemonMessage::ControlGroup { serial: s, action: GroupAction::Freeze, expires: Some(_) })
                        if s == serial
                ));
                return (serial, second, at);
            }
        }
        panic!("the brake freezes the newest job");
    }

    // Near the cliff until it authorizes killing the newest job; returns the cliff pass.
    fn authorize_newest_kill(
        queue: &mut Queue,
        newest: &mut mpsc::Receiver<DaemonMessage>,
        at: SystemTime,
    ) -> impl Fn(&mut Queue, SystemTime) + use<> {
        let near = near_cliff();
        let cliff = move |queue: &mut Queue, at: SystemTime| {
            queue.observe_cliff(at, Some(near));
            queue.advance_control(at);
        };
        cliff(queue, at);
        let serial = prepared(newest);
        queue.group_ready(3, serial);
        queue.advance_control(at);
        assert!(matches!(
            newest.try_recv(),
            Ok(DaemonMessage::CliffKill { serial: s, expires: Some(_), .. }) if s == serial
        ));
        cliff
    }

    fn is_prepare(client: &mut mpsc::Receiver<DaemonMessage>) -> bool {
        std::iter::from_fn(|| client.try_recv().ok())
            .any(|message| matches!(message, DaemonMessage::PrepareGroup { .. }))
    }

    #[test]
    fn an_unacknowledged_freeze_expires_drops_its_client_and_frees_the_brake() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let [_, mut middle, mut newest] = started_clients(&mut queue, now, GroupControl::Brake);
        let (serial, second, authorized) = authorize_newest_freeze(&mut queue, &mut newest);
        // `maq run` is paused before its acknowledgement (or before it read the action: the
        // daemon sees the same). The authorization holds for one tick and delays grants.
        queue.advance_control(authorized + Duration::from_millis(999));
        assert!(newest.try_recv().is_err());
        // While it is pending, admission waits with `Reason::Brake` (pressure permitting).
        assert!(queue.controls.pending.is_some());
        let expired = authorized + Config::cautious().tick;
        queue.advance_control(expired);
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Close)));
        let brake_holds_admission = queue.controls.pending.is_some()
            || queue
                .jobs
                .values()
                .any(|job| job.control != GroupControl::None && job.held_by_brake());
        assert!(
            !brake_holds_admission,
            "admission no longer waits for the brake"
        );
        let dropped = |queue: &Queue| {
            let jobs = queue.status(expired);
            let job = jobs.iter().find(|job| job.id == 3).expect("dropped job");
            (job.state, job.reservation)
        };
        assert_eq!(
            dropped(&queue),
            (State::Orphan, 1),
            "a possible freeze keeps its reservation"
        );
        // A late acknowledgement from the dropped connection changes nothing.
        queue.group_controlled(3, serial, true, expired);
        assert_eq!(dropped(&queue), (State::Orphan, 1));
        // The brake goes on with the owned jobs after its freeze interval.
        let frozen_next = (second + 1..second + 30).any(|seconds| {
            sample(&mut queue, seconds, 60);
            matches!(middle.try_recv(), Ok(DaemonMessage::PrepareGroup { .. }))
        });
        assert!(frozen_next, "the middle job is frozen next");
        assert!(newest.try_recv().is_err());
    }

    fn notices(queue: &mut Queue) -> Vec<String> {
        queue
            .take_notices()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn gate_changes_and_control_outcomes_are_noticed_for_the_log() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        assert_eq!(notices(&mut queue), ["gate open"]);
        let [_, mut middle, mut newest] = started_clients(&mut queue, now, GroupControl::Brake);
        let (serial, second, at) = authorize_newest_freeze(&mut queue, &mut newest);
        assert_eq!(notices(&mut queue), ["gate closed"]);
        queue.group_controlled(3, serial, true, at);
        assert_eq!(
            notices(&mut queue),
            [format!("freeze job 3 serial {serial}: applied")]
        );
        let next = (second + 1..second + 30).find_map(|seconds| {
            let at = sample(&mut queue, seconds, 60);
            match middle.try_recv() {
                Ok(DaemonMessage::PrepareGroup { serial }) => Some((serial, at)),
                _ => None,
            }
        });
        let (serial, at) = next.expect("the middle job is frozen next");
        queue.group_ready(2, serial);
        queue.advance_control(at);
        queue.group_controlled(2, serial, false, at);
        assert_eq!(
            notices(&mut queue),
            [format!(
                "freeze job 2 serial {serial}: refused by the kernel"
            )]
        );
    }

    #[test]
    fn an_expired_or_abandoned_control_is_noticed_with_an_unknown_outcome() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let [_, _, mut newest] = started_clients(&mut queue, now, GroupControl::Brake);
        let (serial, _, authorized) = authorize_newest_freeze(&mut queue, &mut newest);
        queue.take_notices();
        queue.advance_control(authorized + Config::cautious().tick);
        assert_eq!(
            notices(&mut queue),
            [format!(
                "freeze job 3 serial {serial}: outcome unknown (authorization expired)"
            )]
        );

        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let [_, _, mut newest] = started_clients(&mut queue, start, GroupControl::Cliff);
        let _cliff = authorize_newest_kill(&mut queue, &mut newest, start);
        queue.take_notices();
        queue.disconnected(3, start);
        let [notice] = &notices(&mut queue)[..] else {
            panic!("one notice")
        };
        assert!(
            notice.starts_with("cliff kill job 3 serial ")
                && notice.ends_with(" attempt 1: outcome unknown (client disconnected)"),
            "{notice}"
        );
    }

    #[test]
    fn a_close_that_finds_a_full_channel_is_retried() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let _clients = [1, 2].map(|id| request(&mut queue, id, 1, now));
        let (reply, mut newest) = mpsc::channel(8);
        let filler = reply.clone();
        queue.request(3, queue_request(now), reply, now);
        queue.admit(now);
        for (id, pgid) in [(1, 101), (2, 102), (3, 103)] {
            queue.started(id, pgid, GroupControl::Brake);
        }
        while newest.try_recv().is_ok() {}
        let (_, _, authorized) = authorize_newest_freeze(&mut queue, &mut newest);
        while filler.try_send(DaemonMessage::StatusEnd).is_ok() {}
        let expired = authorized + Config::cautious().tick;
        queue.advance_control(expired);
        let backlog = std::iter::from_fn(|| newest.try_recv().ok()).count();
        assert_eq!(
            backlog, 8,
            "the session was backed up: the first close did not fit"
        );
        queue.advance_control(expired + Duration::from_millis(10));
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Close)));
        queue.advance_control(expired + Duration::from_millis(20));
        assert!(newest.try_recv().is_err(), "one close only");
    }

    #[test]
    fn an_expired_cliff_kill_holds_the_cliff_until_its_group_is_gone() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let [mut oldest, mut middle, mut newest] =
            started_clients(&mut queue, start, GroupControl::Cliff);
        let cliff = authorize_newest_kill(&mut queue, &mut newest, start);
        let expired = start + Config::cautious().tick;
        cliff(&mut queue, expired);
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Close)));
        // A paused `maq run` may still deliver its kill: no other kill while its group may live.
        for second in 2..=30 {
            cliff(&mut queue, start + Duration::from_secs(second));
            assert!(middle.try_recv().is_err(), "second {second}");
        }
        queue.reap_orphans(|pgid| pgid != 103);
        let gone = start + Duration::from_secs(31);
        cliff(&mut queue, gone);
        // Seeing the group gone restarts the kill interval.
        for second in 1..10 {
            cliff(&mut queue, gone + Duration::from_secs(second));
            assert!(
                middle.try_recv().is_err(),
                "second {second} after the group ended"
            );
        }
        cliff(&mut queue, gone + Config::cautious().cliff_kill_interval);
        assert!(is_prepare(&mut middle));
        assert!(oldest.try_recv().is_err());
    }

    #[test]
    fn an_expired_cliff_kill_ends_its_hold_when_the_owner_redeclares() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(start, Some(pressure(130, PressureLevel::Normal)));
        let [_, mut middle, mut newest] = started_clients(&mut queue, start, GroupControl::Cliff);
        let cliff = authorize_newest_kill(&mut queue, &mut newest, start);
        let mut declaration = running_declaration(103, timestamp(start), 1);
        declaration.start_order = queue.start_order(3);
        for second in 1..4 {
            cliff(&mut queue, start + Duration::from_secs(second));
        }
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Close)));
        // `maq run` resumes, reads the end of its connection and redeclares its group.
        let back = start + Duration::from_secs(4);
        let (reply, mut returned) = mpsc::channel(8);
        queue.redeclare(4, declaration, reply, back);
        assert!(
            queue.status(back).iter().all(|job| job.id != 3),
            "the record moved"
        );
        cliff(&mut queue, back);
        // The redeclaration restarts the kill interval.
        for second in 1..10 {
            cliff(&mut queue, back + Duration::from_secs(second));
            assert!(middle.try_recv().is_err(), "second {second}");
            assert!(!is_prepare(&mut returned), "second {second}");
        }
        cliff(&mut queue, back + Config::cautious().cliff_kill_interval);
        assert!(is_prepare(&mut middle) || is_prepare(&mut returned));
    }

    #[test]
    fn brake_uses_the_rolling_average_and_never_targets_an_exiting_group() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut middle = request(&mut queue, 2, 1, now);
        let mut newest = request(&mut queue, 3, 1, now);
        queue.admit(now);
        for (id, client) in [(1, &mut oldest), (2, &mut middle), (3, &mut newest)] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(
                id,
                100 + i32::try_from(id).expect("fixture group"),
                GroupControl::Brake,
            );
        }
        queue.exiting(3);
        assert!(matches!(
            newest.try_recv(),
            Ok(DaemonMessage::ExitAcknowledged)
        ));
        for (seconds, reading) in (1..).zip([110, 110, 110, 110, 60]) {
            sample(&mut queue, seconds, reading);
            assert!(oldest.try_recv().is_err());
            assert!(newest.try_recv().is_err());
            assert!(middle.try_recv().is_err(), "average is at least 1.0");
        }
        let now = sample(&mut queue, 6, 60);
        control(&mut queue, 2, &mut middle, GroupAction::Freeze, now);
    }

    #[test]
    fn brake_preserves_reservations_and_resumes_in_start_order_before_granting() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut middle = request(&mut queue, 2, 1, now);
        let mut newest = request(&mut queue, 3, 1, now);
        queue.admit(now);
        for (id, client) in [(1, &mut oldest), (2, &mut middle), (3, &mut newest)] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(
                id,
                100 + i32::try_from(id).expect("fixture group"),
                GroupControl::Brake,
            );
        }
        queue.record_usage(
            3,
            Some(JobUsage {
                footprint: 12,
                cpu_seconds: 0.0,
            }),
        );
        for seconds in 1..=26 {
            let now = sample(&mut queue, seconds, 90);
            let (id, client) = match seconds {
                5 => (3, &mut newest),
                25 => (2, &mut middle),
                _ => continue,
            };
            let serial = control(&mut queue, id, client, GroupAction::Freeze, now);
            // The wrong connection and a stale serial cannot confirm an action.
            queue.group_controlled(1, serial, true, now);
            queue.group_controlled(id, serial - 1, true, now);
            assert!(
                queue
                    .status(now)
                    .iter()
                    .any(|job| job.id == id && job.state == State::Running)
            );
            if id == 3 {
                for footprint in [15, 2] {
                    queue.record_usage(
                        3,
                        Some(JobUsage {
                            footprint,
                            cpu_seconds: 0.0,
                        }),
                    );
                }
            }
            queue.group_controlled(id, serial, true, now);
        }
        queue.record_usage(
            3,
            Some(JobUsage {
                footprint: 2,
                cpu_seconds: 0.0,
            }),
        );
        let now = sample(&mut queue, 27, 125);
        let snapshot = queue.status(now);
        let frozen = snapshot.iter().find(|job| job.id == 3).expect("frozen job");
        assert_eq!(
            (frozen.state, frozen.footprint, frozen.reservation),
            (State::Frozen, Some(2), 15)
        );
        let mut waiting = request(&mut queue, 4, 1, now);

        for seconds in 28..=58 {
            let now = sample(&mut queue, seconds, 126);
            queue.admit(now);
            assert!(
                !waiting
                    .try_recv()
                    .is_ok_and(|reply| matches!(reply, DaemonMessage::Grant { .. }))
            );
            match seconds {
                38 => {
                    let serial = control(&mut queue, 2, &mut middle, GroupAction::Resume, now);
                    queue.group_controlled(2, serial, true, now);
                    assert!(newest.try_recv().is_err());
                }
                58 => {
                    let serial = control(&mut queue, 3, &mut newest, GroupAction::Resume, now);
                    queue.group_controlled(3, serial, true, now);
                    queue.admit(now);
                    assert!(matches!(
                        waiting.try_recv(),
                        Ok(DaemonMessage::Grant { id: 4, .. })
                    ));
                }
                _ => {
                    assert!(middle.try_recv().is_err(), "early resume at {seconds}");
                    assert!(newest.try_recv().is_err(), "early resume at {seconds}");
                }
            }
            assert!(oldest.try_recv().is_err());
        }
    }

    #[test]
    fn brake_doubles_each_refreeze_calm_time_to_160_seconds_and_resets_at_five_minutes() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut newest = request(&mut queue, 2, 1, now);
        queue.admit(now);
        assert!(matches!(oldest.try_recv(), Ok(DaemonMessage::Grant { .. })));
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);

        let mut seconds = 0;
        for (running, calm) in [
            (0, 10),
            (21, 20),
            (21, 40),
            (21, 80),
            (21, 160),
            (21, 160),
            (295, 10),
        ] {
            seconds += running;
            sample(&mut queue, seconds, 130);
            for _ in 0..4 {
                seconds += 1;
                sample(&mut queue, seconds, 90);
                assert!(newest.try_recv().is_err());
            }
            seconds += 1;
            let now = sample(&mut queue, seconds, 90);
            let serial = control(&mut queue, 2, &mut newest, GroupAction::Freeze, now);
            queue.group_controlled(2, serial, true, now);

            for _ in 0..calm {
                seconds += 1;
                sample(&mut queue, seconds, 126);
                assert!(newest.try_recv().is_err(), "calm time is {calm}s");
            }
            seconds += 1;
            let now = sample(&mut queue, seconds, 126);
            let serial = control(&mut queue, 2, &mut newest, GroupAction::Resume, now);
            queue.group_controlled(2, serial, true, now);
        }
        assert!(oldest.try_recv().is_err());
    }

    #[test]
    fn falls_back_to_the_oldest_frozen_job_when_the_last_runner_finishes() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut newer = request(&mut queue, 2, 1, now);
        let mut newest = request(&mut queue, 3, 1, now);
        queue.admit(now);
        assert!(matches!(oldest.try_recv(), Ok(DaemonMessage::Grant { .. })));
        assert!(matches!(newer.try_recv(), Ok(DaemonMessage::Grant { .. })));
        assert!(matches!(newest.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);
        queue.started(3, 103, GroupControl::Brake);
        for seconds in 1..=25 {
            let now = sample(&mut queue, seconds, 90);
            let (id, client) = match seconds {
                5 => (3, &mut newest),
                25 => (2, &mut newer),
                _ => continue,
            };
            let serial = control(&mut queue, id, client, GroupAction::Freeze, now);
            queue.group_controlled(id, serial, true, now);
        }
        let now = sample(&mut queue, 26, 90);
        queue.done(1, 0, now, |_| false);
        queue.advance_control(now);
        let serial = control(&mut queue, 2, &mut newer, GroupAction::Resume, now);
        queue.group_controlled(2, serial, true, now);
        assert!(newest.try_recv().is_err());
        queue.done(2, 0, now, |_| false);
        queue.advance_control(now);
        let serial = control(&mut queue, 3, &mut newest, GroupAction::Resume, now);
        queue.group_controlled(3, serial, true, now);
        assert_eq!(queue.oldest_running_job(), Some(3));
    }

    #[test]
    fn late_readiness_and_a_queued_completion_cannot_authorize_a_stale_freeze() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut older = request(&mut queue, 1, 1, now);
        let mut newer = request(&mut queue, 2, 1, now);
        queue.admit(now);
        assert!(matches!(older.try_recv(), Ok(DaemonMessage::Grant { .. })));
        assert!(matches!(newer.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);
        for seconds in 1..=5 {
            sample(&mut queue, seconds, 90);
        }
        let first = prepared(&mut newer);
        queue.group_ready(2, first);
        let now = sample(&mut queue, 6, 90);
        let second = prepared(&mut newer);
        assert!(second > first);
        queue.group_ready(2, first);
        queue.advance_control(now);
        assert!(
            newer.try_recv().is_err(),
            "late readiness cannot authorize a retry"
        );
        queue.group_ready(2, second);
        queue.done(1, 0, now, |_| false);
        queue.advance_control(now);
        assert!(
            newer.try_recv().is_err(),
            "the sole runner cannot be stopped"
        );
    }

    #[test]
    fn an_ownerless_frozen_group_keeps_its_reservation_and_does_not_block_owned_jobs() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut middle = request(&mut queue, 2, 4, now);
        let mut newest = request(&mut queue, 3, 1, now);
        queue.admit(now);
        for (id, client) in [(1, &mut oldest), (2, &mut middle), (3, &mut newest)] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
            queue.started(
                id,
                100 + i32::try_from(id).expect("fixture group"),
                GroupControl::Brake,
            );
        }
        for seconds in 1..=25 {
            let now = sample(&mut queue, seconds, 90);
            if seconds == 5 {
                let serial = control(&mut queue, 3, &mut newest, GroupAction::Freeze, now);
                queue.group_controlled(3, serial, true, now);
            } else if seconds == 25 {
                control(&mut queue, 2, &mut middle, GroupAction::Freeze, now);
                queue.disconnected(2, now); // delivery may have succeeded without an ACK
            }
        }
        for seconds in 26..36 {
            sample(&mut queue, seconds, 126);
            assert!(newest.try_recv().is_err());
        }
        let now = sample(&mut queue, 36, 126);
        let serial = control(&mut queue, 3, &mut newest, GroupAction::Resume, now);
        queue.group_controlled(3, serial, true, now);
        let mut next = request(&mut queue, 4, 44, now);
        let mut too_large = request(&mut queue, 5, 1, now);
        queue.admit(now);
        assert!(matches!(
            next.try_recv(),
            Ok(DaemonMessage::Grant { id: 4, .. })
        ));
        assert!(matches!(
            too_large.try_recv(),
            Ok(DaemonMessage::State {
                reason: Reason::Memory,
                ..
            })
        ));
        assert!(
            queue
                .status(now)
                .iter()
                .any(|job| job.id == 2 && job.state == State::Orphan && job.reservation == 4)
        );
        assert!(middle.try_recv().is_err());
    }

    #[test]
    fn brake_controls_only_owned_groups_and_clears_the_frozen_state_after_exit_thaw() {
        let mut queue = Queue::new(Config::cautious(), 100);
        let now = sample(&mut queue, 0, 130);
        let mut oldest = request(&mut queue, 1, 1, now);
        let mut owned = request(&mut queue, 2, 1, now);
        let mut legacy = request(&mut queue, 3, 1, now);
        let mut orphan = request(&mut queue, 4, 1, now);
        queue.admit(now);
        for client in [&mut oldest, &mut owned, &mut legacy, &mut orphan] {
            assert!(matches!(client.try_recv(), Ok(DaemonMessage::Grant { .. })));
        }
        queue.started(1, 101, GroupControl::Brake);
        queue.started(2, 102, GroupControl::Brake);
        queue.started(3, 103, GroupControl::None);
        queue.started(4, 104, GroupControl::Brake);
        queue.disconnected(4, now);
        for seconds in 1..5 {
            sample(&mut queue, seconds, 90);
        }
        let now = sample(&mut queue, 5, 90);
        let serial = control(&mut queue, 2, &mut owned, GroupAction::Freeze, now);
        assert!(oldest.try_recv().is_err());
        assert!(legacy.try_recv().is_err());
        assert!(orphan.try_recv().is_err());
        queue.group_controlled(2, serial, true, now);

        let state = |queue: &Queue| {
            queue
                .status(now)
                .into_iter()
                .find(|job| job.id == 2)
                .expect("owned job")
                .state
        };
        queue.exit_thawed(2);
        assert_eq!(
            state(&queue),
            State::Frozen,
            "thaw requires an exit request"
        );
        queue.exiting(2);
        assert!(matches!(
            owned.try_recv(),
            Ok(DaemonMessage::ExitAcknowledged)
        ));
        queue.exit_thawed(2);
        assert_eq!(state(&queue), State::Running);
    }

    #[test]
    fn the_balanced_gate_ignores_a_one_second_dip_and_closes_on_a_low_average() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::default(), 100);
        let at = |seconds| start + Duration::from_secs(seconds);
        for seconds in 0..=4 {
            queue.observe_pressure(at(seconds), Some(pressure(300, PressureLevel::Normal)));
        }
        queue.observe_pressure(at(5), Some(pressure(60, PressureLevel::Warning)));
        let mut first = request(&mut queue, 1, 1, at(5));
        queue.admit(at(5));
        assert!(
            matches!(first.try_recv(), Ok(DaemonMessage::Grant { id: 1, .. })),
            "a one-second dip must not close the gate"
        );
        for seconds in 6..=11 {
            queue.observe_pressure(at(seconds), Some(pressure(90, PressureLevel::Warning)));
        }
        let mut second = request(&mut queue, 2, 1, at(11));
        queue.admit(at(11));
        while let Ok(message) = second.try_recv() {
            assert!(
                !matches!(message, DaemonMessage::Grant { .. }),
                "a 5 s average of 0.90 closes the gate"
            );
        }
    }

    #[test]
    fn pressure_gate_requires_continuous_calm_even_after_the_level_drops() {
        let start = UNIX_EPOCH + Duration::from_secs(1);
        let mut queue = Queue::new(Config::cautious(), 100);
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
                ..Config::cautious()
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
        queue.started(1, 123, GroupControl::Brake);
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

        queue.disconnected(1, now);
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
                ..Config::cautious()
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
        queue.started(1, 100, GroupControl::Brake);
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

        queue.done(1, 0, limit, |_| false);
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
        let mut queue = Queue::new(Config::cautious(), 100);
        queue.observe_pressure(now, Some(pressure(200, PressureLevel::Normal)));
        let mut job = request(&mut queue, 1, 4, now);
        queue.admit(now);
        assert!(matches!(job.try_recv(), Ok(DaemonMessage::Grant { .. })));
        queue.started(1, 123, GroupControl::Brake);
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
        assert_eq!(queue.done(1, 8, now, |_| false), 12);
        assert!(queue.status(now).is_empty());
    }
}
