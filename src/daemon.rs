use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};

use crate::cli;
use crate::client::Signals;
use crate::config::Config;
use crate::ffi;
use crate::log::{Writer, stamp};
use crate::measurement::{CliffCounters, CounterReader, Pressure, PressureLevel};
use crate::protocol::{
    self, ClientMessage, DaemonMessage, Frame, PREVIOUS_VERSION, Reason, VERSION,
};
use crate::queue::{GroupControl, JobId, Queue, Replies};

enum Event {
    Message(JobId, ClientMessage, Replies),
    Closed(JobId),
}

struct SocketFile(PathBuf);

/// Notices held while the sink is backed up; past this they are counted as lost.
const PENDING_NOTICES: usize = 64;

/// One tick's readings, formatted when written so its cliff delta can name its span.
struct Sample {
    seq: u64,
    at: SystemTime,
    lines: Vec<String>,
    cliff: Result<CliffCounters, String>,
    after: Vec<String>,
    wanted: bool,
}

/// The daemon's log policy (#18): a snapshot every `log_snapshot_interval`, every tick while
/// armed, the `log_ring` before arming, and notices as they happen.
struct TickLog {
    sink: SyncSender<String>,
    ring: VecDeque<Sample>,
    /// Ticks kept in memory: the arming tick and the `log_ring` before it.
    ring_size: usize,
    /// A green, idle Mac still gets a full line pair this often, in ticks.
    snapshot_every: u64,
    seq: u64,
    /// The last sample the sink took, and the last one meant to be written.
    written: Option<u64>,
    wanted: Option<u64>,
    /// The cliff counters of the last written sample, the base of the next delta.
    base: Option<(SystemTime, CliffCounters)>,
    /// Wanted samples that left the ring before the sink took them.
    lost: usize,
    /// The read failures of the last tick, so a lasting one is written once.
    failure: Option<String>,
    notices: Vec<String>,
    lost_notices: usize,
}

impl TickLog {
    fn new(sink: SyncSender<String>, config: &Config) -> Self {
        // Whole ticks, at least one; validation bounds the ring at 10 minutes.
        let ticks = |span: Duration| (span.as_millis() / config.tick.as_millis()).max(1);
        let ring_size = usize::try_from(ticks(config.log_ring)).unwrap_or(usize::MAX) + 1;
        Self {
            sink,
            ring: VecDeque::with_capacity(ring_size + 1),
            ring_size,
            snapshot_every: u64::try_from(ticks(config.log_snapshot_interval)).unwrap_or(u64::MAX),
            seq: 0,
            written: None,
            wanted: None,
            base: None,
            lost: 0,
            failure: None,
            notices: Vec::new(),
            lost_notices: 0,
        }
    }

    fn unwritten(&self, sample: &Sample) -> bool {
        self.written.is_none_or(|written| sample.seq > written)
    }

    fn record(&mut self, mut sample: Sample, armed: bool, failures: String) {
        self.seq += 1;
        sample.seq = self.seq;
        let failed = !failures.is_empty();
        let failure_changed = if failed {
            self.failure.as_ref() != Some(&failures)
        } else {
            self.failure.is_some()
        };
        self.failure = failed.then_some(failures);
        sample.wanted = armed
            || failure_changed
            || self
                .wanted
                .is_none_or(|wanted| sample.seq - wanted >= self.snapshot_every);
        if sample.wanted {
            self.wanted = Some(sample.seq);
        }
        self.ring.push_back(sample);
        if armed {
            // Once armed, the ring is owed to the log: a tick of it lost to the sink is counted.
            let written = self.written;
            for sample in &mut self.ring {
                if written.is_none_or(|written| sample.seq > written) {
                    sample.wanted = true;
                }
            }
        }
        while self.ring.len() > self.ring_size {
            let old = self.ring.pop_front().expect("the ring is over its size");
            if old.wanted && self.unwritten(&old) {
                self.lost += 1;
            }
        }
        let send: Vec<_> = self
            .ring
            .iter()
            .filter(|sample| self.unwritten(sample) && (armed || sample.wanted))
            .collect();
        let Some(last) = send.last() else {
            return;
        };
        let mut text = String::new();
        if self.lost > 0 {
            let _ = writeln!(
                text,
                "{} skipped {} tick report(s) while the log sink was backed up",
                stamp(last.at),
                self.lost
            );
        }
        let mut base = self.base;
        for sample in &send {
            let at = stamp(sample.at);
            for line in &sample.lines {
                let _ = writeln!(text, "{at} {line}");
            }
            match &sample.cliff {
                Ok(current) => {
                    let _ = write!(text, "{at} cliff counters={current:?} delta=");
                    match base {
                        Some((since, previous)) => {
                            let span = sample.at.duration_since(since).unwrap_or_default();
                            let _ = writeln!(
                                text,
                                "{:?} over {:.1}s",
                                current.delta(previous),
                                span.as_secs_f64()
                            );
                        }
                        None => text.push_str("none\n"),
                    }
                    base = Some((sample.at, *current));
                }
                Err(error) => {
                    let _ = writeln!(text, "{at} could not read cliff counters: {error}");
                }
            }
            for line in &sample.after {
                let _ = writeln!(text, "{at} {line}");
            }
        }
        let last = last.seq;
        if self.sink.try_send(text).is_ok() {
            self.written = Some(last);
            self.base = base;
            self.lost = 0;
        }
    }

    /// Writes the queue's notices, stamped when first seen, or holds them for the next call.
    fn notices(&mut self, queue: &mut Queue, now: SystemTime) {
        for notice in queue.take_notices() {
            if self.notices.len() < PENDING_NOTICES {
                self.notices.push(format!("{} {notice}", stamp(now)));
            } else {
                self.lost_notices += 1;
            }
        }
        if self.notices.is_empty() {
            return;
        }
        let mut text = String::new();
        if self.lost_notices > 0 {
            let _ = writeln!(
                text,
                "{} lost {} notice(s) while the log sink was backed up",
                stamp(now),
                self.lost_notices
            );
        }
        for line in &self.notices {
            let _ = writeln!(text, "{line}");
        }
        if self.sink.try_send(text).is_ok() {
            self.notices.clear();
            self.lost_notices = 0;
        }
    }
}

/// The log writes every tick while any sign of danger lasts.
fn armed(
    config: &Config,
    pressure: Option<Pressure>,
    cliff: Option<CliffCounters>,
    frozen: bool,
    cliff_near: bool,
) -> bool {
    #[expect(
        clippy::cast_precision_loss,
        reason = "the kernel supplies u32 compressor counts"
    )]
    let high = |used: u64, limit: u64| {
        limit != 0 && used as f64 / limit as f64 > config.log_arm_compressor_ratio
    };
    frozen
        || cliff_near
        || pressure.is_some_and(|pressure| {
            !matches!(pressure.level, PressureLevel::Normal)
                || pressure.ratio() < config.gate_close_ratio
        })
        || cliff.is_some_and(|cliff| {
            high(cliff.segments, cliff.segment_limit)
                || high(cliff.compressed_pages, cliff.compressed_page_limit)
        })
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) async fn run(path: &Path, config: Config) -> io::Result<()> {
    validate_daemon_user(ffi::effective_user())?;
    let signals = Signals::new()?;
    ffi::private_socket_umask();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    // The lock file stays in place so all contenders open the same inode.
    let _lock = ffi::lock_file(Path::new(&lock_path), false)
        .map_err(|error| io::Error::other(format!("cannot lock daemon socket: {error}")))?;
    let listener = bind(path).await?;
    let _socket = SocketFile(path.to_path_buf());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let mut queue = Queue::new(config, ffi::physical_ram()?);
    let anchor = SystemTime::now();
    let elapsed = Instant::now();
    queue.start_recovery(anchor, ffi::monotonic_epoch()?);
    serve(listener, queue, || anchor + elapsed.elapsed(), signals).await
}

async fn bind(path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Err(error)
            if error.kind() == io::ErrorKind::AddrInUse
                && fs::symlink_metadata(path)?.file_type().is_socket() =>
        {
            // A previous protocol image may already be serving without this lock.
            let probe = time::timeout(Duration::from_secs(1), UnixStream::connect(path)).await;
            if matches!(probe, Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused) {
                fs::remove_file(path)?;
                UnixListener::bind(path)
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

fn validate_daemon_user(user: libc::uid_t) -> io::Result<()> {
    if user == 0 {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon must run as the user",
        ))
    } else {
        Ok(())
    }
}

async fn serve(
    listener: UnixListener,
    mut queue: Queue,
    now: impl Fn() -> SystemTime,
    mut signals: Signals,
) -> io::Result<()> {
    let user = ffi::effective_user();
    let (events, mut incoming) = mpsc::channel(64);
    let mut next_id = 1u64;
    let mut tick = time::interval(queue.config().tick);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let counters = ffi::MacCounters;
    // A slow or undrained diagnostics sink must not stop the queue owner.
    let (sink, output) = sync_channel::<String>(8);
    let mut log = TickLog::new(sink, queue.config());
    let writer = Writer::new(
        cli::home().ok().map(|home| queue.config().log_path(&home)),
        queue.config().log_max_size,
    );
    std::thread::Builder::new()
        .name("maq diagnostics".into())
        .spawn(move || {
            for message in output {
                writer.write(message);
            }
        })?;
    let mut accept_after = time::Instant::now();
    loop {
        tokio::select! {
            _ = signals.recv() => return Ok(()),
            accepted = async {
                time::sleep_until(accept_after).await;
                listener.accept().await
            } => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) => continue,
                    Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)) => {
                        // Keep servicing jobs whose connections already own descriptors.
                        accept_after = time::Instant::now() + std::time::Duration::from_millis(100);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if ffi::peer_is_user(&stream, user).unwrap_or(false) {
                    let id = next_id;
                    next_id = next_id.checked_add(1).ok_or_else(|| io::Error::other("job IDs exhausted"))?;
                    let events = events.clone();
                    tokio::spawn(async move {
                        let _ = session(stream, id, &events).await;
                        let _ = events.send(Event::Closed(id)).await;
                    });
                }
            }
            Some(event) = incoming.recv() => {
                let received_at = now();
                handle_event(&mut queue, event, received_at);
                drain_events(&mut queue, &mut incoming, received_at);
                let checked_at = now();
                queue.advance_control(checked_at);
                queue.admit(checked_at);
                log.notices(&mut queue, checked_at);
            }
            _ = tick.tick() => {
                drain_events(&mut queue, &mut incoming, now());
                queue.reap_orphans(ffi::group_exists);
                sample_tick(&mut queue, &counters, &mut log, now());
                let checked_at = now();
                queue.advance_control(checked_at);
                queue.admit(checked_at);
                log.notices(&mut queue, checked_at);
            }
        }
    }
}

// Drain a bounded snapshot so a queued completion or exit can invalidate
// a prepare before it is authorized, without starving the pressure tick.
fn drain_events(queue: &mut Queue, incoming: &mut mpsc::Receiver<Event>, now: SystemTime) {
    for _ in 0..incoming.len() {
        let Ok(event) = incoming.try_recv() else {
            break;
        };
        handle_event(queue, event, now);
    }
}

fn handle_event(queue: &mut Queue, event: Event, now: SystemTime) {
    match event {
        Event::Closed(id) | Event::Message(id, ClientMessage::Cancel, _) => {
            queue.disconnected(id, now);
        }
        Event::Message(id, ClientMessage::Request(request), replies) => {
            queue.request(id, request, replies, now);
        }
        Event::Message(id, ClientMessage::Redeclare(declaration), replies) => {
            queue.redeclare(id, declaration, replies.clone(), now);
            if let Some(order) = queue.start_order(id) {
                let _ = replies.try_send(DaemonMessage::StartedRecorded { order });
            }
        }
        Event::Message(
            id,
            ClientMessage::Started {
                pgid,
                control,
                cliff_control,
            },
            replies,
        ) => {
            let control = match (control, cliff_control) {
                (true, true) => GroupControl::Cliff,
                (true, false) => GroupControl::Brake,
                (false, _) => GroupControl::None,
            };
            queue.started(id, pgid, control);
            if let Some(order) = queue.start_order(id) {
                let _ = replies.try_send(DaemonMessage::StartedRecorded { order });
            }
        }
        Event::Message(id, ClientMessage::GroupReady { serial }, _) => {
            queue.group_ready(id, serial);
        }
        Event::Message(id, ClientMessage::GroupControlled { serial, applied }, _) => {
            queue.group_controlled(id, serial, applied, now);
        }
        Event::Message(id, ClientMessage::Exiting, _) => {
            queue.exiting(id);
        }
        Event::Message(id, ClientMessage::ExitThawed, _) => queue.exit_thawed(id),
        Event::Message(id, ClientMessage::Done { peak, .. }, replies) => {
            let peak = queue.done(id, peak, now, ffi::group_exists);
            let _ = replies.try_send(DaemonMessage::Finished { peak });
        }
        Event::Message(_, ClientMessage::Status, replies) => {
            let _ = replies.try_send(DaemonMessage::Status {
                jobs: queue.status(now),
            });
        }
        Event::Message(_, ClientMessage::Hello { .. }, _) => {}
    }
}

fn sample_tick(
    queue: &mut Queue,
    counters: &impl CounterReader,
    log: &mut TickLog,
    now: SystemTime,
) {
    let mut lines = Vec::new();
    let mut failures = String::new();
    let pressure = match counters.pressure() {
        Ok(pressure) => {
            lines.push(format!(
                "pressure nc/c={:.6} nc_pages={} compressor_pages={} level={:?}",
                pressure.ratio(),
                pressure.noncompressed_pages,
                pressure.compressor_pages,
                pressure.level
            ));
            Some(pressure)
        }
        Err(error) => {
            let line = format!("could not read memory pressure: {error}");
            failures.push_str(&line);
            failures.push('\n');
            lines.push(line);
            None
        }
    };
    for (id, pgid) in queue.jobs_to_measure() {
        let usage = counters.job_usage(pgid).inspect_err(|error| {
            let line = format!("could not measure pgid {pgid}: {error}");
            failures.push_str(&line);
            failures.push('\n');
            lines.push(line);
        });
        queue.record_usage(id, usage.ok());
    }
    queue.observe_pressure(now, pressure);
    queue.report_frozen(now);
    let cliff = counters.cliff().map_err(|error| error.to_string());
    if let Err(error) = &cliff {
        failures.push_str(error);
    }
    queue.observe_cliff(now, cliff.as_ref().ok().copied());
    let mut after = Vec::new();
    if queue.cliff_has_no_victim() {
        after.push(String::from(
            "cliff near: no eligible queue job to kill. Pressure may come from outside the queue or from ownerless groups",
        ));
    }
    let armed = armed(
        queue.config(),
        pressure,
        cliff.as_ref().ok().copied(),
        queue.has_frozen_job(),
        queue.cliff_near(),
    );
    let sample = Sample {
        seq: 0,
        at: now,
        lines,
        cliff,
        after,
        wanted: false,
    };
    log.record(sample, armed, failures);
}

async fn session(
    mut socket: UnixStream,
    id: JobId,
    events: &mpsc::Sender<Event>,
) -> io::Result<()> {
    let (read, mut write) = socket.split();
    let mut reader = BufReader::new(read);
    let mut frame = Frame::requests();
    let version = match frame.read(&mut reader).await? {
        Some(ClientMessage::Hello {
            v: v @ (VERSION | PREVIOUS_VERSION),
        }) => {
            protocol::send(&mut write, &DaemonMessage::Welcome { v }).await?;
            v
        }
        Some(ClientMessage::Hello { .. }) => {
            return protocol::send(
                &mut write,
                &DaemonMessage::Refused {
                    message: String::from("protocol version refused, run maq service install"),
                },
            )
            .await;
        }
        _ => return Ok(()),
    };

    let (replies, mut outbound) = mpsc::channel(8);
    loop {
        tokio::select! {
            message = frame.read(&mut reader) => {
                let Some(message) = message? else { return Ok(()); };
                if events.send(Event::Message(id, message, replies.clone())).await.is_err() {
                    return Ok(());
                }
            }
            Some(message) = outbound.recv() => match message {
                DaemonMessage::Status { jobs } => {
                    for mut job in jobs {
                        if version == PREVIOUS_VERSION {
                            job.downgrade();
                        }
                        protocol::send(&mut write, &DaemonMessage::Status { jobs: vec![job] }).await?;
                    }
                    protocol::send(&mut write, &DaemonMessage::StatusEnd).await?;
                }
                DaemonMessage::StartedRecorded { .. } if version == PREVIOUS_VERSION => {}
                DaemonMessage::State { reason, .. }
                    if version == PREVIOUS_VERSION && !matches!(reason, Reason::Memory | Reason::Head) => {}
                // Dropping the socket: the client reads what was sent, then the end (#7).
                DaemonMessage::Close => return Ok(()),
                message => protocol::send(&mut write, &message).await?,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::{JobUsage, Pressure, PressureLevel};

    #[test]
    fn daemon_requires_a_nonroot_uid() {
        assert!(validate_daemon_user(501).is_ok());
        assert_eq!(
            validate_daemon_user(0)
                .expect_err("root daemon refused")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    struct Counters(Option<CliffCounters>);
    impl CounterReader for Counters {
        fn pressure(&self) -> io::Result<Pressure> {
            Err(io::Error::other("no pressure sample"))
        }
        fn job_usage(&self, _pgid: i32) -> io::Result<JobUsage> {
            unreachable!("no jobs to measure")
        }
        fn cliff(&self) -> io::Result<CliffCounters> {
            self.0.ok_or_else(|| io::Error::other("no cliff sample"))
        }
    }

    #[test]
    fn cliff_tick_logs_each_threshold_only_when_near_and_no_victim_exists() {
        const MIB: u64 = 1024 * 1024;
        let safe = CliffCounters {
            segments: 89,
            segment_limit: 100,
            compressed_pages: 89,
            compressed_page_limit: 100,
            swap_total_bytes: 1024 * MIB,
            swap_used_bytes: 768 * MIB,
            swap_free_bytes: 256 * MIB,
            vm_disk_free_bytes: 7936 * MIB,
        };
        let low = CliffCounters {
            swap_free_bytes: 255 * MIB,
            vm_disk_free_bytes: 8192 * MIB,
            ..safe
        };
        let growing = CliffCounters {
            swap_total_bytes: 2048 * MIB,
            ..low
        };
        let mut queue = Queue::new(Config::default(), 100);
        let (sink, output) = sync_channel(1);
        let mut log = TickLog::new(sink, queue.config());
        let mut check = |second, counters, near| {
            let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(second);
            sample_tick(&mut queue, &Counters(counters), &mut log, now);
            let messages = output.try_recv().unwrap_or_default();
            if near {
                assert!(
                    messages.contains("outside the queue or from ownerless groups"),
                    "{messages}"
                );
            }
            assert_eq!(
                messages.contains("no eligible queue job to kill"),
                near,
                "second {second}: {messages}"
            );
        };
        for (i, (sample, near)) in [
            (safe, false),
            (
                CliffCounters {
                    segments: 90,
                    ..safe
                },
                true,
            ),
            (
                CliffCounters {
                    compressed_pages: 90,
                    ..safe
                },
                true,
            ),
            (
                CliffCounters {
                    vm_disk_free_bytes: safe.vm_disk_free_bytes - 1,
                    ..safe
                },
                true,
            ),
            (
                CliffCounters {
                    segment_limit: 0,
                    compressed_page_limit: 0,
                    ..safe
                },
                false,
            ),
            (
                CliffCounters {
                    vm_disk_free_bytes: u64::MAX,
                    ..safe
                },
                false,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            check(u64::try_from(i).expect("fixture time"), Some(sample), near);
        }
        for second in 6..=22 {
            check(second, Some(low), second == 22);
        }
        for second in 23..=38 {
            check(second, Some(growing), false);
        }
        check(39, None, false);
        check(40, Some(growing), false);
        check(57, Some(growing), false);
        check(58, Some(safe), false);
        check(59, Some(low), false);
    }

    /// A Mac whose counters the test sets between ticks.
    struct Mac {
        level: PressureLevel,
        noncompressed_pages: u64,
        segments: u64,
    }

    impl Mac {
        fn green() -> Self {
            Self {
                level: PressureLevel::Normal,
                noncompressed_pages: 300,
                segments: 10,
            }
        }
    }

    impl CounterReader for Mac {
        fn pressure(&self) -> io::Result<Pressure> {
            Ok(Pressure {
                noncompressed_pages: self.noncompressed_pages,
                compressor_pages: 100,
                level: self.level,
            })
        }
        fn job_usage(&self, _pgid: i32) -> io::Result<JobUsage> {
            unreachable!("no jobs to measure")
        }
        fn cliff(&self) -> io::Result<CliffCounters> {
            Ok(CliffCounters {
                segments: self.segments,
                segment_limit: 100,
                compressed_pages: 1,
                compressed_page_limit: 100,
                swap_total_bytes: 1 << 40,
                swap_used_bytes: 0,
                swap_free_bytes: 1 << 40,
                vm_disk_free_bytes: 1 << 40,
            })
        }
    }

    fn second(second: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(second)
    }

    struct Ticks {
        queue: Queue,
        log: TickLog,
        output: std::sync::mpsc::Receiver<String>,
    }

    impl Ticks {
        fn new(capacity: usize) -> Self {
            Self::configured(capacity, Config::default())
        }

        fn configured(capacity: usize, config: Config) -> Self {
            let (sink, output) = sync_channel(capacity);
            Self {
                log: TickLog::new(sink, &config),
                queue: Queue::new(config, 100),
                output,
            }
        }

        /// Runs the ticks and returns each one's report, `None` when it wrote nothing.
        fn run(
            &mut self,
            mac: &impl CounterReader,
            seconds: std::ops::RangeInclusive<u64>,
        ) -> Vec<Option<String>> {
            seconds
                .map(|at| {
                    sample_tick(&mut self.queue, mac, &mut self.log, second(at));
                    self.output.try_recv().ok()
                })
                .collect()
        }
    }

    #[test]
    fn an_idle_green_mac_logs_one_snapshot_a_minute() {
        let mut ticks = Ticks::new(8);
        let reports = ticks.run(&Mac::green(), 0..=120);
        let written: Vec<_> = reports
            .iter()
            .enumerate()
            .filter_map(|(at, report)| report.as_ref().map(|report| (at, report)))
            .collect();
        assert_eq!(
            written.iter().map(|(at, _)| *at).collect::<Vec<_>>(),
            [0, 60, 120]
        );
        let (_, minute) = written[1];
        assert!(
            minute.contains("1970-01-01T00:01:00.000Z pressure nc/c=3.000000"),
            "{minute}"
        );
        assert!(
            minute.contains("1970-01-01T00:01:00.000Z cliff counters="),
            "{minute}"
        );
        assert!(minute.contains("over 60.0s"), "{minute}");
        assert!(!minute.contains("skipped"), "{minute}");
    }

    #[test]
    fn arming_writes_the_last_30_ticks_then_every_tick_until_the_mac_is_calm() {
        let mut ticks = Ticks::new(64);
        assert!(
            ticks.run(&Mac::green(), 0..=39)[1..]
                .iter()
                .all(Option::is_none)
        );
        let warning = Mac {
            level: PressureLevel::Warning,
            ..Mac::green()
        };
        let armed = ticks.run(&warning, 40..=49);
        let first = armed[0].as_ref().expect("the arming tick writes");
        assert!(!first.contains("00:00:09.000Z"), "{first}");
        for at in 10..=40 {
            let stamp = format!("1970-01-01T00:00:{at:02}.000Z cliff counters=");
            assert!(first.contains(&stamp), "{stamp} absent: {first}");
        }
        assert!(first.contains("level=Warning"), "{first}");
        // The first ring line's delta reaches back to the snapshot at second 0.
        assert!(first.contains("over 10.0s"), "{first}");
        for report in &armed[1..] {
            let report = report.as_ref().expect("an armed tick writes");
            assert_eq!(report.matches(" cliff counters=").count(), 1, "{report}");
            assert!(report.contains("over 1.0s"), "{report}");
        }
        let calm = ticks.run(&Mac::green(), 50..=109);
        assert!(calm[..59].iter().all(Option::is_none));
        assert!(
            calm[59].is_some(),
            "a snapshot 60 ticks after the last line"
        );
    }

    #[test]
    fn the_log_settings_set_the_ring_the_snapshot_and_the_arming_share() {
        let config = Config {
            log_ring: Duration::from_secs(5),
            log_snapshot_interval: Duration::from_secs(10),
            log_arm_compressor_ratio: 0.9,
            ..Config::default()
        };
        let mut ticks = Ticks::configured(64, config);
        let busy_compressor = Mac {
            segments: 60,
            ..Mac::green()
        };
        let idle = ticks.run(&busy_compressor, 0..=29);
        let written: Vec<_> = (0..30).filter(|&at| idle[at].is_some()).collect();
        assert_eq!(written, [0, 10, 20]);
        let warning = Mac {
            level: PressureLevel::Warning,
            ..Mac::green()
        };
        let armed = ticks.run(&warning, 30..=30);
        let first = armed[0].as_ref().expect("the arming tick writes");
        assert!(!first.contains("00:00:24.000Z"), "{first}");
        for at in 25..=30 {
            let stamp = format!("1970-01-01T00:00:{at:02}.000Z cliff counters=");
            assert!(first.contains(&stamp), "{stamp} absent: {first}");
        }
    }

    #[test]
    fn each_sign_of_danger_arms_the_log() {
        let config = Config::default();
        let pressure = |noncompressed_pages, level| {
            Some(Pressure {
                noncompressed_pages,
                compressor_pages: 100,
                level,
            })
        };
        let cliff = |segments, compressed_pages| {
            Some(CliffCounters {
                segments,
                segment_limit: 100,
                compressed_pages,
                compressed_page_limit: 100,
                swap_total_bytes: 0,
                swap_used_bytes: 0,
                swap_free_bytes: 0,
                vm_disk_free_bytes: 0,
            })
        };
        let green = pressure(300, PressureLevel::Normal);
        let low = cliff(50, 50);
        assert!(!armed(&config, green, low, false, false));
        assert!(!armed(&config, None, None, false, false));
        assert!(armed(
            &config,
            pressure(300, PressureLevel::Warning),
            low,
            false,
            false
        ));
        assert!(armed(
            &config,
            pressure(300, PressureLevel::Unknown),
            low,
            false,
            false
        ));
        assert!(armed(
            &config,
            pressure(99, PressureLevel::Normal),
            low,
            false,
            false
        ));
        assert!(!armed(
            &config,
            pressure(100, PressureLevel::Normal),
            low,
            false,
            false
        ));
        assert!(armed(&config, green, cliff(51, 1), false, false));
        assert!(armed(&config, green, cliff(1, 51), false, false));
        assert!(armed(&config, green, low, true, false));
        assert!(armed(&config, green, low, false, true));
    }

    #[test]
    fn a_backed_up_sink_counts_only_the_lines_it_lost_and_the_delta_spans_the_gap() {
        let mut ticks = Ticks::new(1);
        let warning = Mac {
            level: PressureLevel::Warning,
            ..Mac::green()
        };
        for at in 0..=39 {
            sample_tick(&mut ticks.queue, &warning, &mut ticks.log, second(at));
        }
        assert!(
            ticks
                .output
                .try_recv()
                .expect("first report")
                .contains("delta=none")
        );
        let recovered = ticks.run(&warning, 40..=40)[0]
            .clone()
            .expect("recovered report");
        // Ticks 1 to 9 left the ring unwritten; 10 to 40 are written late.
        assert!(
            recovered.contains("skipped 9 tick report(s) while the log sink was backed up"),
            "{recovered}"
        );
        assert!(recovered.contains("00:00:10.000Z cliff"), "{recovered}");
        assert!(recovered.contains("over 10.0s"), "{recovered}");
        let next = ticks.run(&warning, 41..=41)[0]
            .clone()
            .expect("next report");
        assert!(!next.contains("skipped"), "{next}");
    }

    #[test]
    fn ring_ticks_lost_after_arming_on_a_backed_up_sink_are_counted() {
        let mut ticks = Ticks::new(1);
        ticks.run(&Mac::green(), 0..=29);
        ticks
            .log
            .sink
            .try_send(String::from("filler"))
            .expect("fill the sink");
        let warning = Mac {
            level: PressureLevel::Warning,
            ..Mac::green()
        };
        // Arming at 30 cannot write its ring of 0 to 29; by 70 all of it has left the ring.
        for at in 30..=70 {
            sample_tick(&mut ticks.queue, &warning, &mut ticks.log, second(at));
        }
        assert_eq!(ticks.output.try_recv().expect("filler"), "filler");
        let recovered = ticks.run(&warning, 71..=71)[0]
            .clone()
            .expect("recovered report");
        // Written: 0. Meant to be written once armed: 1 to 71. Still in the ring: 41 to 71.
        assert!(
            recovered.contains("skipped 40 tick report(s) while the log sink was backed up"),
            "{recovered}"
        );
    }

    #[test]
    fn a_lasting_read_failure_is_written_once_and_its_recovery_writes_a_baseline() {
        struct Broken;
        impl CounterReader for Broken {
            fn pressure(&self) -> io::Result<Pressure> {
                Err(io::Error::other("no pressure sample"))
            }
            fn job_usage(&self, _pgid: i32) -> io::Result<JobUsage> {
                unreachable!("no jobs to measure")
            }
            fn cliff(&self) -> io::Result<CliffCounters> {
                Mac::green().cliff()
            }
        }
        let mut ticks = Ticks::new(8);
        ticks.run(&Mac::green(), 0..=0);
        let failing = ticks.run(&Broken, 1..=5);
        assert!(
            failing[0]
                .as_ref()
                .expect("first failure")
                .contains("could not read memory pressure")
        );
        assert!(failing[1..].iter().all(Option::is_none));
        let recovered = ticks.run(&Mac::green(), 6..=6)[0]
            .clone()
            .expect("baseline");
        assert!(recovered.contains("pressure nc/c="), "{recovered}");
    }

    #[test]
    fn notices_are_written_with_their_time_and_wait_out_a_backed_up_sink() {
        let mut ticks = Ticks::new(1);
        ticks
            .log
            .sink
            .try_send(String::from("filler"))
            .expect("fill the sink");
        ticks
            .queue
            .observe_pressure(second(0), Mac::green().pressure().ok());
        ticks.log.notices(&mut ticks.queue, second(0));
        assert_eq!(ticks.output.try_recv().expect("filler"), "filler");
        ticks.queue.observe_pressure(second(1), None);
        ticks.log.notices(&mut ticks.queue, second(1));
        assert_eq!(
            ticks.output.try_recv().expect("notices"),
            "1970-01-01T00:00:00.000Z gate open\n1970-01-01T00:00:01.000Z gate closed\n"
        );
    }
}
