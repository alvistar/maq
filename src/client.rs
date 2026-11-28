use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tokio::time::{self, Instant};

use crate::cli::{diagnostic, memory};
use crate::config::Config;
use crate::ffi;
use crate::protocol::{
    self, ClientMessage, DaemonMessage, Frame, GroupAction, HEARTBEAT, JobStatus, Reason,
    Redeclaration, Request, State, VERSION,
};

const SETUP_ERROR: i32 = 125;
const DAEMON_RETRY: Duration = Duration::from_secs(30);

pub(crate) struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }
}

struct Session {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    frame: Frame,
}

impl Session {
    async fn hello(socket: UnixStream) -> io::Result<Self> {
        let (read, writer) = socket.into_split();
        let mut session = Self {
            reader: BufReader::new(read),
            writer,
            frame: Frame::default(),
        };
        session.send(&ClientMessage::Hello { v: VERSION }).await?;
        match session.receive().await? {
            DaemonMessage::Welcome { v: VERSION } => Ok(session),
            DaemonMessage::Refused { message } => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "protocol version refused, run maq service install",
            )),
        }
    }

    async fn send(&mut self, message: &ClientMessage) -> io::Result<()> {
        protocol::send(&mut self.writer, message).await
    }

    async fn receive(&mut self) -> io::Result<DaemonMessage> {
        self.frame.read(&mut self.reader).await?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon disconnected, run maq service install",
            )
        })
    }
}

fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

async fn connect(path: &Path, deadline: Instant) -> io::Result<Session> {
    let result = time::timeout_at(deadline, async {
        loop {
            match async { Session::hello(UnixStream::connect(path).await?).await }.await {
                Err(error) if disconnected(&error) => time::sleep(Duration::from_millis(100)).await,
                result => return result,
            }
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "daemon not running, run maq service install",
        ))
    })
}

fn command(argv: &[OsString]) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

fn exec_error(error: &io::Error) -> i32 {
    diagnostic(error);
    match error.kind() {
        io::ErrorKind::NotFound => 127,
        io::ErrorKind::PermissionDenied => 126,
        _ if matches!(
            error.raw_os_error(),
            Some(
                libc::ENOEXEC
                    | libc::EISDIR
                    | libc::ENOTDIR
                    | libc::EBADEXEC
                    | libc::EBADARCH
                    | libc::EBADMACHO
                    | libc::ESHLIBVERS
            )
        ) =>
        {
            126
        }
        _ => SETUP_ERROR,
    }
}

pub(crate) fn direct(argv: &[OsString]) -> i32 {
    exec_error(&command(argv).exec())
}

pub(crate) async fn run(path: &Path, mem: Option<u64>, argv: &[OsString]) -> io::Result<i32> {
    let mut signals = Signals::new()?;
    let request = Request {
        mem,
        enqueued_at: protocol::timestamp(SystemTime::now()),
        cwd: std::env::current_dir()?.as_os_str().into(),
        argv: argv.iter().map(|arg| arg.as_os_str().into()).collect(),
        attempt: 1,
        at_head: false,
    };
    let mut memory_request = mem;
    let mut redeclare = false;
    let mut deadline = Instant::now() + DAEMON_RETRY;
    let (mut session, id, nice) = loop {
        let declaration = Request {
            mem: memory_request,
            ..request.clone()
        };
        let message = if redeclare {
            ClientMessage::Redeclare(Redeclaration {
                request: declaration,
                pgid: None,
                started_at: None,
                exiting: false,
            })
        } else {
            ClientMessage::Request(declaration)
        };
        let session = tokio::select! {
            biased;
            sig = signals.recv() => return Ok(128 + sig),
            connected = async {
                let mut session = connect(path, deadline).await?;
                time::timeout_at(deadline, session.send(&message)).await??;
                Ok::<_, io::Error>(session)
            } => connected,
        };
        let mut session = match session {
            Err(error) if disconnected(&error) => {
                redeclare = true;
                continue;
            }
            result => result?,
        };
        let mut accepted = false;
        match wait_for_grant(
            &mut session,
            &mut signals,
            &mut memory_request,
            &mut accepted,
            diagnostic,
        )
        .await
        {
            Ok(WaitResult::Grant { id, nice }) => break (session, id, nice),
            Ok(WaitResult::Cancelled(sig)) => return Ok(128 + sig),
            Err(error) if disconnected(&error) => {
                if !redeclare || accepted {
                    deadline = Instant::now() + DAEMON_RETRY;
                }
                redeclare = true;
            }
            Err(error) => return Err(error),
        }
    };
    let request = Request {
        mem: memory_request,
        ..request
    };
    let (code, command_peak) =
        run_granted(&mut session, &mut signals, argv, id, nice, path, &request).await?;
    let peak = report_done(&mut session, code, command_peak).await;
    if let Some(request) = memory_request.filter(|&request| peak > request) {
        diagnostic(format_args!(
            "peak {} > request {}",
            memory(peak),
            memory(request)
        ));
    }
    Ok(code)
}

async fn report_done(session: &mut Session, exit: i32, command_peak: u64) -> u64 {
    // A stalled or disconnected daemon cannot change the command's exit status.
    let result = time::timeout(Config::default().tick, async {
        session
            .send(&ClientMessage::Done {
                exit,
                peak: command_peak,
            })
            .await?;
        loop {
            match session.receive().await? {
                DaemonMessage::ControlGroup { .. }
                | DaemonMessage::PrepareGroup { .. }
                | DaemonMessage::ExitAcknowledged
                | DaemonMessage::FrozenHeartbeat { .. } => {}
                reply => break Ok(reply),
            }
        }
    })
    .await;
    match result {
        Ok(Ok::<_, io::Error>(DaemonMessage::Finished { peak })) => command_peak.max(peak),
        _ => command_peak,
    }
}

enum WaitResult {
    Grant { id: u64, nice: u8 },
    Cancelled(i32),
}

async fn wait_for_grant(
    session: &mut Session,
    signals: &mut Signals,
    memory_request: &mut Option<u64>,
    accepted: &mut bool,
    mut report: impl FnMut(String),
) -> io::Result<WaitResult> {
    let started = Instant::now();
    let mut heartbeat = time::interval_at(started + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut position = None;
    let mut previous = None;
    loop {
        tokio::select! {
            biased;
            sig = signals.recv() => {
                let _ = session.send(&ClientMessage::Cancel).await;
                return Ok(WaitResult::Cancelled(sig));
            }
            message = session.receive() => match message? {
                DaemonMessage::Accepted { mem } => {
                    if memory_request.is_none() { report(format!("no --mem specified, requesting {}", memory(mem))); }
                    *memory_request = Some(mem);
                    *accepted = true;
                }
                DaemonMessage::State { state: State::Waiting, reason, position: current, need, free } => {
                    position = Some(current);
                    let label = match reason {
                        Reason::Memory => format!("waiting for memory: need {}, {} free in budget",
                            memory(need), memory(free)),
                        Reason::Head => "waiting behind the head".into(),
                        Reason::Pressure => "waiting for the pressure gate".into(),
                        Reason::Measurement => "waiting for job measurements".into(),
                        Reason::Brake => "waiting for the brake".into(),
                        Reason::Restart => "waiting for daemon restart recovery".into(),
                        Reason::Unknown => "waiting".into(),
                    };
                    if previous.as_ref() != Some(&label) {
                        previous = Some(label.clone());
                        report(label);
                    }
                }
                DaemonMessage::Grant { id, nice } => {
                    report("granted".into());
                    return Ok(WaitResult::Grant { id, nice });
                }
                DaemonMessage::Refused { message } => return Err(io::Error::new(io::ErrorKind::PermissionDenied, message)),
                _ => return Err(io::Error::other("unexpected reply while waiting for grant")),
            },
            _ = heartbeat.tick() => {
                if let Some(position) = position {
                    report(format!("still waiting: {}s elapsed, position {position}", started.elapsed().as_secs()));
                }
            }
        }
    }
}

enum Exit {
    Running,
    AwaitingAcknowledgement { signal: i32, deadline: Instant },
    Forwarded,
}

impl Exit {
    fn pending(&self) -> Option<(i32, Instant)> {
        match *self {
            Self::AwaitingAcknowledgement { signal, deadline } => Some((signal, deadline)),
            _ => None,
        }
    }
}

struct RunningJob {
    pgid: i32,
    frozen: bool,
    exit: Exit,
    last_control: u64,
    prepared: Option<u64>,
}

impl RunningJob {
    fn prepare(&mut self, serial: u64) -> bool {
        if serial <= self.last_control || !matches!(self.exit, Exit::Running) {
            return false;
        }
        self.last_control = serial;
        self.prepared = Some(serial);
        true
    }

    fn control(&mut self, serial: u64, action: GroupAction) -> bool {
        if self
            .prepared
            .take_if(|prepared| *prepared == serial)
            .is_none()
        {
            return false;
        }
        // This loop is the only waiter. WNOWAIT checks liveness without freeing
        // the leader's PID, so even an exit right here cannot recycle the PGID.
        if !matches!(self.exit, Exit::Running)
            || !matches!(ffi::child_has_exited(self.pgid), Ok(false))
        {
            return false;
        }
        let signal = match action {
            GroupAction::Freeze => libc::SIGSTOP,
            GroupAction::Resume => libc::SIGCONT,
        };
        if ffi::signal_group(self.pgid, signal).is_err() {
            return false;
        }
        self.frozen = action == GroupAction::Freeze;
        true
    }

    fn thaw(&mut self) -> bool {
        if self.frozen && ffi::signal_group(self.pgid, libc::SIGCONT).is_ok() {
            self.frozen = false;
            return true;
        }
        false
    }

    fn forward_exit(&mut self, signal: i32) -> bool {
        let _ = ffi::signal_group(self.pgid, signal);
        self.exit = Exit::Forwarded;
        self.thaw()
    }

    fn release_on_disconnect(&mut self) -> bool {
        if let Some((signal, _)) = self.exit.pending() {
            self.forward_exit(signal)
        } else {
            self.thaw()
        }
    }
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn send_running(session: &mut Session, message: &ClientMessage) -> bool {
    matches!(
        time::timeout(Config::default().tick, session.send(message)).await,
        Ok(Ok(()))
    )
}

async fn apply_group_control(
    session: &mut Session,
    job: &mut RunningJob,
    notices: &mut BrakeNotices,
    serial: u64,
    action: GroupAction,
) -> bool {
    let applied = job.control(serial, action);
    let connected =
        send_running(session, &ClientMessage::GroupControlled { serial, applied }).await;
    if applied {
        notices.report(match action {
            GroupAction::Freeze => "frozen",
            GroupAction::Resume => "resumed",
        });
    }
    connected
}

struct BrakeNotices {
    sender: SyncSender<(usize, String)>,
    skipped: usize,
}

impl BrakeNotices {
    fn report(&mut self, message: impl Into<String>) {
        if self.sender.try_send((self.skipped, message.into())).is_ok() {
            self.skipped = 0;
        } else {
            self.skipped = self.skipped.saturating_add(1);
        }
    }
}

fn brake_notices() -> (BrakeNotices, oneshot::Receiver<()>) {
    // A full stderr pipe must not strand a stopped group or delay an acknowledgement.
    let (sender, output) = sync_channel::<(usize, String)>(8);
    let (finished, flushed) = oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("maq brake notices".into())
        .spawn(move || {
            // The command may own a TOSTOP terminal while maq reports the brake.
            if ffi::allow_background_tty_output().is_err() {
                return;
            }
            for (skipped, message) in output {
                if skipped != 0 {
                    diagnostic(format_args!(
                        "skipped {skipped} brake notice(s) while stderr was backed up"
                    ));
                }
                diagnostic(message);
            }
            let _ = finished.send(());
        });
    (BrakeNotices { sender, skipped: 0 }, flushed)
}

async fn run_granted(
    session: &mut Session,
    signals: &mut Signals,
    argv: &[OsString],
    id: u64,
    nice: u8,
    path: &Path,
    request: &Request,
) -> io::Result<(i32, u64)> {
    // Subscribe before spawn so even a command that exits immediately wakes the waiter.
    let child_exit = signal(SignalKind::child())?;
    let foreground = ffi::Foreground::capture();
    let mut command = command(argv);
    command.env("MAQ_JOB", id.to_string());
    ffi::prepare_command(
        &mut command,
        foreground.as_ref(),
        session.writer.as_ref().as_raw_fd(),
        nice,
    );
    let child = match tokio::process::Command::from(command).spawn() {
        Ok(child) => child,
        Err(error) => return Ok((exec_error(&error), 0)),
    };
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or_else(|| io::Error::other("spawned command has no process group"))?;
    let job = RunningJob {
        pgid,
        frozen: false,
        exit: Exit::Running,
        last_control: 0,
        prepared: None,
    };
    Ok(wait_for_child(session, signals, child, child_exit, job, path, request).await)
}

#[expect(
    clippy::too_many_lines,
    reason = "one select owns child, session and signal lifecycle"
)]
async fn wait_for_child(
    session: &mut Session,
    signals: &mut Signals,
    mut child: tokio::process::Child,
    mut child_exit: Signal,
    mut job: RunningJob,
    path: &Path,
    request: &Request,
) -> (i32, u64) {
    let (mut notices, flushed) = brake_notices();
    let started_at = protocol::timestamp(SystemTime::now());
    let pgid = job.pgid;
    let mut peak = 0;
    let mut connected = true;
    let mut retry = None;
    let mut recovered = true;
    let mut observe_exit = true;
    let result = loop {
        if observe_exit {
            match ffi::child_has_exited(pgid) {
                Ok(true) => {
                    // Read the lifetime peak while the exited child is still waitable.
                    peak = ffi::process_peak(pgid).unwrap_or_default();
                    // A leader may be killed while its descendants are still stopped.
                    job.thaw();
                    break child.wait().await;
                }
                Ok(false) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    diagnostic(error);
                    observe_exit = false;
                }
            }
        }
        let exit_deadline = job.exit.pending().map(|(_, deadline)| deadline);
        let mut thawed = false;
        let was_connected = connected;
        tokio::select! {
            biased;
            _ = child_exit.recv(), if observe_exit => {}
            status = child.wait(), if !observe_exit => break status,
            sig = signals.recv() => {
                if !matches!(job.exit, Exit::Running) {
                    thawed = job.forward_exit(libc::SIGKILL);
                } else if connected {
                    job.exit = Exit::AwaitingAcknowledgement {
                        signal: sig,
                        deadline: Instant::now() + Config::default().tick,
                    };
                    connected = send_running(session, &ClientMessage::Exiting).await;
                } else {
                    job.forward_exit(sig);
                }
            }
            replacement = async { connect(path, retry.expect("recovery deadline")).await },
                if !connected && retry.is_some() => {
                match replacement {
                    Ok(mut replacement) => {
                        let message = ClientMessage::Redeclare(Redeclaration {
                            request: request.clone(),
                            pgid: Some(pgid),
                            started_at: Some(started_at),
                            exiting: !matches!(job.exit, Exit::Running),
                        });
                        connected = send_running(&mut replacement, &message).await;
                        if connected {
                            job.last_control = 0;
                            job.prepared = None;
                            *session = replacement;
                            recovered = false;
                        } else {
                            // A peer that accepts and immediately closes must not hot-loop.
                            time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                    Err(error) => {
                        notices.report(error.to_string());
                        retry = None;
                    }
                }
            }
            message = session.receive(), if connected => match message {
                Ok(DaemonMessage::Accepted { .. }) => {
                    recovered = true;
                    retry = None;
                }
                Ok(DaemonMessage::Refused { message }) => {
                    notices.report(message);
                    connected = false;
                    retry = None;
                    recovered = false;
                }
                Ok(DaemonMessage::PrepareGroup { serial }) => {
                    if job.prepare(serial) {
                        connected = send_running(session, &ClientMessage::GroupReady { serial }).await;
                    }
                }
                Ok(DaemonMessage::ControlGroup { serial, action }) => {
                    connected = apply_group_control(session, &mut job, &mut notices, serial, action).await;
                }
                Ok(DaemonMessage::ExitAcknowledged) => {
                    if let Some((signal, _)) = job.exit.pending() {
                        thawed = job.forward_exit(signal);
                    }
                }
                Ok(DaemonMessage::FrozenHeartbeat { elapsed, position }) => {
                    if job.frozen {
                        notices.report(format!("still frozen: {elapsed}s elapsed, position {position}"));
                    }
                }
                _ => connected = false,
            },
            () = at(exit_deadline) => {
                connected = false;
            }
        }
        if thawed {
            notices.report("resumed");
            if connected {
                connected = send_running(session, &ClientMessage::ExitThawed).await;
            }
        }
        if was_connected && !connected {
            if recovered {
                retry = Some(Instant::now() + DAEMON_RETRY);
            }
            let _ = session.writer.shutdown().await;
            if job.release_on_disconnect() {
                notices.report("resumed");
            }
        }
    };
    drop(notices);
    let _ = time::timeout(Config::default().tick, flushed).await;
    let code = match result {
        Ok(status) => exit_code(status),
        Err(error) => {
            diagnostic(error);
            SETUP_ERROR
        }
    };
    (code, peak)
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default())
}

pub(crate) async fn status(path: &Path, json: bool) -> io::Result<()> {
    let mut session = Session::hello(UnixStream::connect(path).await?).await?;
    session.send(&ClientMessage::Status).await?;
    let mut jobs = Vec::new();
    loop {
        match session.receive().await? {
            DaemonMessage::Status { jobs: batch } => jobs.extend(batch),
            DaemonMessage::StatusEnd => break,
            _ => return Err(io::Error::other("unexpected status reply")),
        }
    }
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, &jobs)?;
        writeln!(stdout)?;
    } else {
        writeln!(
            stdout,
            "ID\tSTATE\tREQUEST\tRESERVATION\tFOOTPRINT\tWAIT (MS)\tATTEMPT\tCWD\tCOMMAND"
        )?;
        for job in jobs {
            print_job(&mut stdout, &job)?;
        }
    }
    Ok(())
}

fn print_job(output: &mut impl Write, job: &JobStatus) -> io::Result<()> {
    let state = match job.state {
        State::Waiting => "waiting",
        State::Running => "running",
        State::Frozen => "frozen",
        State::Orphan => "orphan",
        State::Lingering => "lingering",
    };
    let footprint = job.footprint.map_or_else(|| "-".into(), memory);
    writeln!(
        output,
        "{}\t{state}\t{}\t{}\t{footprint}\t{}\t{}\t{:?}\t{:?}",
        job.id,
        memory(job.request),
        memory(job.reservation),
        job.wait_time,
        job.attempt,
        job.cwd,
        job.command
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn missing_socket_retries_for_thirty_seconds() {
        let started = Instant::now();
        let error = connect(
            Path::new("/nonexistent/maq-test-retry.sock"),
            started + DAEMON_RETRY,
        )
        .await
        .err()
        .expect("no socket");
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        assert_eq!(
            error.to_string(),
            "daemon not running, run maq service install"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_runs_every_minute_until_grant() {
        let (socket, mut peer) = UnixStream::pair().expect("socket pair");
        let (reader, writer) = socket.into_split();
        let mut session = Session {
            reader: BufReader::new(reader),
            writer,
            frame: Frame::default(),
        };
        let mut signals = Signals::new().expect("signal watchers");
        let (reports, mut emitted) = tokio::sync::mpsc::unbounded_channel();
        let mut requested = Some(1);
        let mut accepted = false;
        let wait = wait_for_grant(
            &mut session,
            &mut signals,
            &mut requested,
            &mut accepted,
            move |message| {
                reports.send(message).expect("report reader");
            },
        );
        let daemon = async {
            protocol::send(
                &mut peer,
                &DaemonMessage::State {
                    state: State::Waiting,
                    reason: Reason::Head,
                    position: 2,
                    need: 1,
                    free: 1,
                },
            )
            .await
            .expect("wait state");
            assert_eq!(
                emitted.recv().await.as_deref(),
                Some("waiting behind the head")
            );
            protocol::send(
                &mut peer,
                &DaemonMessage::State {
                    state: State::Waiting,
                    reason: Reason::Head,
                    position: 2,
                    need: 1,
                    free: 0,
                },
            )
            .await
            .expect("budget changes while the head still blocks");
            assert_eq!(
                emitted.recv().await.as_deref(),
                Some("still waiting: 60s elapsed, position 2")
            );
            assert_eq!(
                emitted.recv().await.as_deref(),
                Some("still waiting: 120s elapsed, position 2")
            );
            protocol::send(&mut peer, &DaemonMessage::Grant { id: 1, nice: 0 })
                .await
                .expect("grant");
            assert_eq!(emitted.recv().await.as_deref(), Some("granted"));
        };
        let (result, ()) = time::timeout(Duration::from_secs(125), async {
            tokio::join!(wait, daemon)
        })
        .await
        .expect("two heartbeats and a grant");
        assert!(matches!(result, Ok(WaitResult::Grant { id: 1, nice: 0 })));
    }
}
