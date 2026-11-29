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

use crate::cli::diagnostic;
use crate::client::Signals;
use crate::config::Config;
use crate::ffi;
use crate::measurement::{CliffCounters, CounterReader};
use crate::protocol::{
    self, ClientMessage, DaemonMessage, Frame, PREVIOUS_VERSION, Reason, VERSION,
};
use crate::queue::{GroupControl, JobId, Queue, Replies};

enum Event {
    Message(JobId, ClientMessage, Replies),
    Closed(JobId),
}

struct SocketFile(PathBuf);

struct TickLog {
    sink: SyncSender<String>,
    previous_cliff: Option<CliffCounters>,
    skipped: usize,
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
    let mut log = TickLog {
        sink,
        previous_cliff: None,
        skipped: 0,
    };
    std::thread::Builder::new()
        .name("maq diagnostics".into())
        .spawn(move || {
            for message in output {
                diagnostic(message);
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
            }
            _ = tick.tick() => {
                drain_events(&mut queue, &mut incoming, now());
                queue.reap_orphans(ffi::group_exists);
                sample_tick(&mut queue, &counters, &mut log, now());
                let checked_at = now();
                queue.advance_control(checked_at);
                queue.admit(checked_at);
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
    let mut messages = String::new();
    if log.skipped > 0 {
        let _ = writeln!(
            messages,
            "skipped {} tick report(s) while the log sink was backed up",
            log.skipped
        );
    }
    let pressure = match counters.pressure() {
        Ok(pressure) => {
            let ratio = pressure.ratio();
            let _ = writeln!(
                messages,
                "pressure nc/c={ratio:.6} nc_pages={} compressor_pages={} level={:?}",
                pressure.noncompressed_pages, pressure.compressor_pages, pressure.level
            );
            Some(pressure)
        }
        Err(error) => {
            let _ = writeln!(messages, "could not read memory pressure: {error}");
            None
        }
    };
    for (id, pgid) in queue.jobs_to_measure() {
        let usage = counters.job_usage(pgid).inspect_err(|error| {
            let _ = writeln!(messages, "could not measure pgid {pgid}: {error}");
        });
        queue.record_usage(id, usage.ok());
    }
    queue.observe_pressure(now, pressure);
    queue.report_frozen(now);
    let cliff = match counters.cliff() {
        Ok(current) => {
            let delta = log.previous_cliff.map(|previous| current.delta(previous));
            let _ = writeln!(messages, "cliff counters={current:?} delta={delta:?}");
            Some(current)
        }
        Err(error) => {
            let _ = writeln!(messages, "could not read cliff counters: {error}");
            None
        }
    };
    queue.observe_cliff(now, cliff);
    if queue.cliff_has_no_victim() {
        let _ = writeln!(
            messages,
            "cliff near: no eligible queue job to kill. Pressure may come from outside the queue or from ownerless groups"
        );
    }
    if log.sink.try_send(messages).is_ok() {
        log.previous_cliff = cliff;
        log.skipped = 0;
    } else {
        log.skipped = log.skipped.saturating_add(1);
    }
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
    use crate::measurement::{JobUsage, Pressure};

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
        let mut log = TickLog {
            sink,
            previous_cliff: None,
            skipped: 0,
        };
        let mut check = |second, counters, near| {
            let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(second);
            sample_tick(&mut queue, &Counters(counters), &mut log, now);
            let messages = output.try_recv().expect("tick report");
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

    #[test]
    fn cliff_delta_spans_dropped_reports_when_the_log_recovers() {
        struct Counters(u64);
        impl CounterReader for Counters {
            fn pressure(&self) -> io::Result<Pressure> {
                Err(io::Error::other("no pressure sample"))
            }
            fn job_usage(&self, _pgid: i32) -> io::Result<JobUsage> {
                unreachable!("no jobs to measure")
            }
            fn cliff(&self) -> io::Result<CliffCounters> {
                Ok(CliffCounters {
                    segments: self.0,
                    segment_limit: 1000,
                    compressed_pages: 1,
                    compressed_page_limit: 2,
                    swap_total_bytes: 100,
                    swap_used_bytes: 10,
                    swap_free_bytes: 90,
                    vm_disk_free_bytes: 90,
                })
            }
        }

        let now = SystemTime::UNIX_EPOCH;
        let mut queue = Queue::new(Config::default(), 100);
        let (sink, output) = sync_channel(1);
        let mut log = TickLog {
            sink,
            previous_cliff: None,
            skipped: 0,
        };
        sample_tick(&mut queue, &Counters(100), &mut log, now);
        sample_tick(&mut queue, &Counters(101), &mut log, now);
        assert!(
            output
                .try_recv()
                .expect("first report")
                .contains("delta=None")
        );
        sample_tick(&mut queue, &Counters(105), &mut log, now);
        let next = output.try_recv().expect("next report");
        assert!(
            next.contains("delta=Some(CliffCounters { segments: 5,"),
            "{next}"
        );
        assert!(next.contains("skipped 1 tick report"), "{next}");
    }
}
