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
    RecordedOrder, Redeclaration, Request, State, VERSION,
};

const SETUP_ERROR: i32 = 125;
const DAEMON_RETRY: Duration = Duration::from_secs(30);
const KILLED: i32 = 128 + libc::SIGKILL;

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
    result.unwrap_or_else(|_| Err(daemon_timeout()))
}

fn daemon_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "daemon did not respond, run maq service install",
    )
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
    let mut session = None;
    let mut enqueue_order = None;
    let mut request = Request {
        mem,
        enqueued_at: protocol::timestamp(SystemTime::now()),
        cwd: std::env::current_dir()?.as_os_str().into(),
        argv: argv.iter().map(|arg| arg.as_os_str().into()).collect(),
        attempt: 1,
        at_head: false,
        previous_peak: None,
    };
    loop {
        let (status, peak) = run_attempt(
            &mut session,
            path,
            &mut signals,
            argv,
            &mut request,
            &mut enqueue_order,
        )
        .await?;
        match status {
            AttemptStatus::Exited(code) | AttemptStatus::Undrained(code) => return Ok(code),
            AttemptStatus::Cliff { max_attempts } if request.attempt < max_attempts => {
                request.attempt += 1;
                request.at_head = true;
                request.previous_peak = Some(peak);
            }
            AttemptStatus::Cliff { .. } => {
                diagnostic(format_args!(
                    "killed at the cliff {} times, not retrying",
                    request.attempt
                ));
                return Ok(KILLED);
            }
        }
    }
}

enum AttemptStatus {
    Exited(i32),
    Cliff { max_attempts: u32 },
    Undrained(i32),
}

async fn run_attempt(
    session: &mut Option<Session>,
    path: &Path,
    signals: &mut Signals,
    argv: &[OsString],
    request: &mut Request,
    enqueue_order: &mut Option<RecordedOrder>,
) -> io::Result<(AttemptStatus, u64)> {
    let mut waiting = Waiting {
        memory_request: request.mem,
        enqueue_order: *enqueue_order,
        requeued: request.at_head,
        accepted: false,
    };
    let mut redeclare = false;
    let mut deadline = Instant::now() + DAEMON_RETRY;
    let (mut connected, status, command_peak) = loop {
        let declaration = Request {
            mem: waiting.memory_request,
            ..request.clone()
        };
        let message = if redeclare {
            ClientMessage::Redeclare(Redeclaration {
                request: declaration,
                pgid: None,
                started_at: None,
                start_order: None,
                enqueue_order: waiting.enqueue_order,
                exiting: false,
                cliff_control: false,
            })
        } else {
            ClientMessage::Request(declaration)
        };
        let connection = tokio::select! {
            biased;
            sig = signals.recv() => return Ok((AttemptStatus::Exited(128 + sig), 0)),
            connected = declare_job(session, path, &message, deadline) => connected,
        };
        let mut connected = match connection {
            Err(error) if disconnected(&error) => {
                redeclare = true;
                continue;
            }
            result => result?,
        };
        waiting.accepted = false;
        match wait_for_grant(
            &mut connected,
            signals,
            &mut waiting,
            redeclare.then_some(deadline),
            diagnostic,
        )
        .await
        {
            Ok(WaitResult::Grant { id, nice }) => {
                request.mem = waiting.memory_request;
                *enqueue_order = waiting.enqueue_order;
                // The running declaration describes only this attempt.
                request.previous_peak = None;
                match run_granted(
                    &mut connected,
                    signals,
                    argv,
                    id,
                    nice,
                    path,
                    (request, *enqueue_order),
                )
                .await
                {
                    Ok((status, peak)) => break (connected, status, peak),
                    Err(error) if ffi::start_announcement_failed(&error) => {
                        // The pre-exec failure proves the command did not run.
                        if !redeclare || waiting.accepted {
                            deadline = Instant::now() + DAEMON_RETRY;
                        }
                        redeclare = true;
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(WaitResult::Cancelled(sig)) => return Ok((AttemptStatus::Exited(128 + sig), 0)),
            Err(error) if disconnected(&error) => {
                if !redeclare || waiting.accepted {
                    deadline = Instant::now() + DAEMON_RETRY;
                }
                redeclare = true;
            }
            Err(error) => return Err(error),
        }
    };
    let code = match status {
        AttemptStatus::Exited(code) => code,
        AttemptStatus::Cliff { max_attempts } if request.attempt < max_attempts => {
            *session = Some(connected);
            return Ok((status, command_peak));
        }
        AttemptStatus::Cliff { .. } => KILLED,
        AttemptStatus::Undrained(_) => return Ok((status, command_peak)),
    };
    let peak = report_done(&mut connected, code, command_peak, waiting.memory_request).await;
    Ok((status, peak))
}

async fn declare_job(
    reused: &mut Option<Session>,
    path: &Path,
    message: &ClientMessage,
    deadline: Instant,
) -> io::Result<Session> {
    let mut session = match reused.take() {
        Some(session) => session,
        None => connect(path, deadline).await?,
    };
    time::timeout_at(deadline, session.send(message))
        .await
        .map_err(|_| daemon_timeout())??;
    Ok(session)
}

fn peak_warning(peak: u64, request: u64) -> Option<String> {
    (peak > request).then(|| format!("peak {} > request {}", memory(peak), memory(request)))
}

async fn report_done(
    session: &mut Session,
    exit: i32,
    command_peak: u64,
    memory_request: Option<u64>,
) -> u64 {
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
                | DaemonMessage::CliffKill { .. }
                | DaemonMessage::PrepareGroup { .. }
                | DaemonMessage::ExitAcknowledged
                | DaemonMessage::FrozenHeartbeat { .. }
                | DaemonMessage::StartedRecorded { .. } => {}
                reply => break Ok(reply),
            }
        }
    })
    .await;
    let peak = match result {
        Ok(Ok::<_, io::Error>(DaemonMessage::Finished { peak })) => command_peak.max(peak),
        _ => command_peak,
    };
    if let Some(warning) = memory_request.and_then(|request| peak_warning(peak, request)) {
        diagnostic(warning);
    }
    peak
}

enum WaitResult {
    Grant { id: u64, nice: u8 },
    Cancelled(i32),
}

struct Waiting {
    memory_request: Option<u64>,
    enqueue_order: Option<RecordedOrder>,
    requeued: bool,
    accepted: bool,
}

async fn wait_for_grant(
    session: &mut Session,
    signals: &mut Signals,
    waiting: &mut Waiting,
    recovery_deadline: Option<Instant>,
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
                DaemonMessage::Accepted { mem, previous_peak, enqueue_order } => {
                    if std::mem::take(&mut waiting.requeued) {
                        if let Some(warning) = previous_peak.and_then(|peak| peak_warning(peak, mem)) {
                            report(warning);
                        }
                        report("requeued at the head".into());
                    } else if waiting.memory_request.is_none() {
                        report(format!("no --mem specified, requesting {}", memory(mem)));
                    }
                    waiting.memory_request = Some(mem);
                    waiting.enqueue_order = enqueue_order.or(waiting.enqueue_order);
                    waiting.accepted = true;
                }
                DaemonMessage::FrozenHeartbeat { .. } if waiting.requeued => {}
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
            () = at(recovery_deadline), if !waiting.accepted => return Err(daemon_timeout()),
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
    Cliff { max_attempts: u32 },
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
    attempt: u32,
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

    fn control(&mut self, serial: u64, action: GroupAction, expires: Option<u64>) -> bool {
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
        // Checked last, right before the signal. The daemon treats a late delivery that still
        // gets through as possible (#7, models/control.qnt).
        if expires.is_some_and(|expires| ffi::shared_clock().is_none_or(|now| now >= expires)) {
            return false;
        }
        let signal = match action {
            GroupAction::Freeze => libc::SIGSTOP,
            GroupAction::Resume => libc::SIGCONT,
            GroupAction::CliffKill => libc::SIGKILL,
        };
        if ffi::signal_group(self.pgid, signal).is_err() {
            return false;
        }
        self.frozen = action == GroupAction::Freeze;
        true
    }

    fn cliff_kill(
        &mut self,
        serial: u64,
        attempt: u32,
        max_attempts: u32,
        expires: Option<u64>,
    ) -> bool {
        if attempt != self.attempt
            || attempt > max_attempts
            || !self.control(serial, GroupAction::CliffKill, expires)
        {
            return false;
        }
        self.exit = Exit::Cliff { max_attempts };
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

async fn acknowledge_group_control(
    session: &mut Session,
    notices: &mut BrakeNotices,
    serial: u64,
    action: GroupAction,
    applied: bool,
) -> bool {
    let connected =
        send_running(session, &ClientMessage::GroupControlled { serial, applied }).await;
    if applied {
        match action {
            GroupAction::Freeze => notices.report("frozen"),
            GroupAction::Resume => notices.report("resumed"),
            GroupAction::CliffKill => {}
        }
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
    declaration: (&Request, Option<RecordedOrder>),
) -> io::Result<(AttemptStatus, u64)> {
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
        Err(error) if ffi::start_announcement_failed(&error) => return Err(error),
        Err(error) => return Ok((AttemptStatus::Exited(exec_error(&error)), 0)),
    };
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or_else(|| io::Error::other("spawned command has no process group"))?;
    let job = RunningJob {
        pgid,
        attempt: declaration.0.attempt,
        frozen: false,
        exit: Exit::Running,
        last_control: 0,
        prepared: None,
    };
    Ok(wait_for_child(session, signals, child, child_exit, job, path, declaration).await)
}

enum GroupExit {
    Confirmed,
    Cancelled(i32),
    Unverified,
}

async fn wait_for_group_exit(pgid: i32, signals: &mut Signals) -> GroupExit {
    // Keep the leader unreaped throughout the probe so the group number cannot be reused.
    loop {
        match ffi::group_has_live_members(pgid) {
            Ok(false) => return GroupExit::Confirmed,
            Ok(true) => {}
            Err(error) => {
                diagnostic(format_args!(
                    "could not confirm cliff victim exited: {error}"
                ));
                return GroupExit::Unverified;
            }
        }
        tokio::select! {
            sig = signals.recv() => return GroupExit::Cancelled(sig),
            () = time::sleep(Duration::from_millis(20)) => {}
        }
    }
}

async fn reap_job(
    job: &mut RunningJob,
    child: &mut tokio::process::Child,
    signals: &mut Signals,
) -> (AttemptStatus, u64) {
    // Read the lifetime peak while the exited child is still waitable.
    let peak = ffi::process_peak(job.pgid).unwrap_or_default();
    let status = if let Exit::Cliff { max_attempts } = job.exit {
        let drained = wait_for_group_exit(job.pgid, signals).await;
        let result = child.wait().await;
        // The leader can finish between the exit check and delivery to the group.
        let killed = result
            .as_ref()
            .is_ok_and(|status| status.signal() == Some(libc::SIGKILL));
        match (drained, killed) {
            (GroupExit::Confirmed, true) => AttemptStatus::Cliff { max_attempts },
            (GroupExit::Confirmed, false) => AttemptStatus::Exited(reap_status(result)),
            (GroupExit::Cancelled(sig), _) => AttemptStatus::Undrained(128 + sig),
            (GroupExit::Unverified, true) => AttemptStatus::Undrained(KILLED),
            (GroupExit::Unverified, false) => AttemptStatus::Undrained(reap_status(result)),
        }
    } else {
        // A leader may be killed while its descendants are still stopped.
        job.thaw();
        AttemptStatus::Exited(reap_status(child.wait().await))
    };
    (status, peak)
}

fn reap_status(result: io::Result<ExitStatus>) -> i32 {
    match result {
        Ok(status) => exit_code(status),
        Err(error) => {
            diagnostic(error);
            SETUP_ERROR
        }
    }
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
    (request, enqueue_order): (&Request, Option<RecordedOrder>),
) -> (AttemptStatus, u64) {
    let (mut notices, flushed) = brake_notices();
    let started_at = protocol::timestamp(SystemTime::now());
    let mut connected = true;
    let mut retry = None;
    let mut recovered = true;
    let mut start_order = None;
    let mut observe_exit = true;
    let result = loop {
        if observe_exit {
            match ffi::child_has_exited(job.pgid) {
                Ok(true) => break reap_job(&mut job, &mut child, signals).await,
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
            status = child.wait(), if !observe_exit => {
                let code = reap_status(status);
                let status = if matches!(job.exit, Exit::Cliff { .. }) {
                    AttemptStatus::Undrained(KILLED)
                } else {
                    AttemptStatus::Exited(code)
                };
                break (status, 0);
            }
            sig = signals.recv() => {
                if matches!(job.exit, Exit::Cliff { .. }) {
                    // A successful group signal can leave a member alive.
                    break (AttemptStatus::Undrained(128 + sig), 0);
                }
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
                if !connected && retry.is_some() && !matches!(job.exit, Exit::Cliff { .. }) => {
                match replacement {
                    Ok(mut replacement) => {
                        let message = ClientMessage::Redeclare(Redeclaration {
                            request: request.clone(),
                            pgid: Some(job.pgid),
                            started_at: Some(started_at),
                            start_order,
                            enqueue_order,
                            exiting: !matches!(job.exit, Exit::Running),
                            cliff_control: true,
                        });
                        connected = matches!(
                            time::timeout_at(retry.expect("recovery deadline"), replacement.send(&message)).await,
                            Ok(Ok(()))
                        );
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
                Ok(DaemonMessage::StartedRecorded { order }) => { start_order = Some(order); }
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
                Ok(DaemonMessage::ControlGroup { serial, action, expires }) => {
                    let applied = job.control(serial, action, expires);
                    connected = acknowledge_group_control(session, &mut notices, serial, action, applied).await;
                }
                Ok(DaemonMessage::CliffKill { serial, attempt: victim_attempt, max_attempts, expires }) => {
                    let applied = job.cliff_kill(serial, victim_attempt, max_attempts, expires);
                    connected = acknowledge_group_control(session, &mut notices, serial, GroupAction::CliffKill, applied).await;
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
            () = at(retry), if connected && !recovered => {
                notices.report(daemon_timeout().to_string());
                connected = false;
                retry = None;
            }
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
    if matches!(result.0, AttemptStatus::Cliff { .. }) {
        notices.report("killed at the cliff");
    }
    drop(notices);
    let _ = time::timeout(Config::default().tick, flushed).await;
    result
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

    const IO_TIMEOUT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn an_action_read_after_its_expiry_is_refused_without_a_signal() {
        let mut command = Command::new("/bin/cat");
        command.stdin(std::process::Stdio::piped()).process_group(0);
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .expect("fixture child");
        let _input = child.stdin.take().expect("keep fixture alive");
        let pgid = i32::try_from(child.id().expect("child PID")).expect("Darwin PID");
        let mut job = RunningJob {
            pgid,
            attempt: 1,
            frozen: false,
            exit: Exit::Running,
            last_control: 0,
            prepared: None,
        };
        // The test clock reads zero: an expiry of zero has passed, one of one has not.
        assert!(job.prepare(1));
        assert!(!job.control(1, GroupAction::Freeze, Some(0)));
        assert!(!job.frozen, "an expired freeze sends no signal");
        assert!(job.prepare(2));
        assert!(!job.cliff_kill(2, 1, 2, Some(0)));
        assert!(matches!(job.exit, Exit::Running));
        assert!(job.prepare(3));
        assert!(job.control(3, GroupAction::Freeze, Some(1)));
        assert!(job.frozen);
        assert!(job.thaw());
        child.kill().await.expect("stop fixture");
    }

    #[tokio::test]
    async fn wrapper_signal_cancels_a_cliff_victim_with_a_live_leader() {
        let (socket, _peer) = UnixStream::pair().expect("socket pair");
        let (reader, writer) = socket.into_split();
        let mut session = Session {
            reader: BufReader::new(reader),
            writer,
            frame: Frame::default(),
        };
        let child_exit = signal(SignalKind::child()).expect("child signal");
        // Use a separate test signal to leave other tests' INT/TERM/HUP watchers alone.
        let mut signals = Signals {
            interrupt: signal(SignalKind::user_defined1()).expect("test interrupt"),
            terminate: signal(SignalKind::terminate()).expect("termination signal"),
            hangup: signal(SignalKind::hangup()).expect("hangup signal"),
        };
        let mut command = Command::new("/bin/cat");
        command.stdin(std::process::Stdio::piped()).process_group(0);
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .expect("fixture child");
        let _input = child.stdin.take().expect("keep fixture alive");
        let pgid = i32::try_from(child.id().expect("child PID")).expect("Darwin PID");
        let job = RunningJob {
            pgid,
            attempt: 1,
            frozen: false,
            exit: Exit::Cliff { max_attempts: 2 },
            last_control: 1,
            prepared: None,
        };
        assert!(
            Command::new("/bin/kill")
                .args(["-USR1", &std::process::id().to_string()])
                .status()
                .expect("send test interrupt")
                .success()
        );
        let request = Request {
            mem: Some(1),
            enqueued_at: 0,
            cwd: std::ffi::OsStr::new("/").into(),
            argv: vec![std::ffi::OsStr::new("/bin/cat").into()],
            attempt: 1,
            at_head: false,
            previous_peak: None,
        };
        let (status, _) = time::timeout(
            Duration::from_secs(1),
            wait_for_child(
                &mut session,
                &mut signals,
                child,
                child_exit,
                job,
                Path::new("/unused"),
                (&request, None),
            ),
        )
        .await
        .expect("wrapper signal cancels waiting for the leader");
        assert!(matches!(status, AttemptStatus::Undrained(code) if code == 128 + libc::SIGINT));
    }

    #[tokio::test]
    async fn cliff_control_preserves_a_command_that_won_the_race_to_exit() {
        let mut child_exit = signal(SignalKind::child()).expect("child signal");
        let mut signals = Signals::new().expect("signal watchers");
        for code in [0, 137] {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", &format!("exit {code}")])
                .process_group(0);
            let mut child = tokio::process::Command::from(command)
                .spawn()
                .expect("fixture child");
            let pgid = i32::try_from(child.id().expect("child PID")).expect("Darwin PID");
            time::timeout(Duration::from_secs(2), async {
                while !ffi::child_has_exited(pgid).expect("observe fixture exit") {
                    child_exit.recv().await;
                }
            })
            .await
            .expect("child exited");
            // The group signal was accepted while the leader was exiting.
            let mut job = RunningJob {
                pgid,
                attempt: 1,
                frozen: false,
                exit: Exit::Cliff { max_attempts: 2 },
                last_control: 1,
                prepared: None,
            };
            let (status, _) = reap_job(&mut job, &mut child, &mut signals).await;
            assert!(
                matches!(status, AttemptStatus::Exited(actual) if actual == code),
                "normal exit {code} must not requeue"
            );
        }
    }

    #[tokio::test]
    async fn a_waiting_redeclaration_times_out_if_the_peer_does_not_accept_it() {
        let directory = tempfile::tempdir_in("/tmp").expect("temporary socket directory");
        let path = directory.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("fake daemon");
        let argv = [OsString::from("/bin/true")];
        let client = run(&path, Some(1), &argv);
        tokio::pin!(client);
        let fake_daemon = async {
            for recovering in [false, true] {
                let (mut socket, _) = listener.accept().await.expect("client");
                let (read, mut writer) = socket.split();
                let mut reader = BufReader::new(read);
                let mut frame = Frame::default();
                let hello: ClientMessage = frame
                    .read(&mut reader)
                    .await
                    .expect("read hello")
                    .expect("hello");
                assert!(matches!(hello, ClientMessage::Hello { v: VERSION }));
                protocol::send(&mut writer, &DaemonMessage::Welcome { v: VERSION })
                    .await
                    .expect("welcome");
                let message: ClientMessage = frame
                    .read(&mut reader)
                    .await
                    .expect("read declaration")
                    .expect("declaration");
                if recovering {
                    assert!(matches!(message, ClientMessage::Redeclare(_)));
                    return socket;
                }
                assert!(matches!(message, ClientMessage::Request(_)));
            }
            unreachable!("fixture must observe a redeclaration");
        };
        let _stalled_peer = tokio::select! {
            result = &mut client => panic!("client returned before redeclaring: {result:?}"),
            peer = time::timeout(IO_TIMEOUT, fake_daemon) => peer.expect("recovery handshake"),
        };
        // The socket handshake has finished. Only the client deadline needs virtual time.
        time::pause();
        let outcome = time::timeout(DAEMON_RETRY + Duration::from_secs(1), client)
            .await
            .expect("client owns the recovery deadline")
            .expect_err("unaccepted redeclaration");
        assert_eq!(outcome.kind(), io::ErrorKind::TimedOut);
        assert!(outcome.to_string().contains("run maq service install"));
    }

    #[tokio::test]
    async fn a_running_redeclaration_times_out_without_interrupting_its_command() {
        let directory = tempfile::tempdir_in("/tmp").expect("temporary socket directory");
        let path = directory.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("replacement daemon");
        let (old, old_peer) = UnixStream::pair().expect("old connection");
        let (reader, writer) = old.into_split();
        let mut session = Session {
            reader: BufReader::new(reader),
            writer,
            frame: Frame::default(),
        };
        let mut signals = Signals::new().expect("signals");
        let child_exit = signal(SignalKind::child()).expect("child signal");
        let mut command = Command::new("/bin/cat");
        command.stdin(std::process::Stdio::piped()).process_group(0);
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .expect("fixture child");
        let input = child.stdin.take().expect("keep child alive");
        let pgid = i32::try_from(child.id().expect("child PID")).expect("Darwin PID");
        let job = RunningJob {
            pgid,
            attempt: 1,
            frozen: false,
            exit: Exit::Running,
            last_control: 0,
            prepared: None,
        };
        let request = Request {
            mem: Some(1),
            enqueued_at: 0,
            cwd: std::ffi::OsStr::new("/").into(),
            argv: vec![std::ffi::OsStr::new("/bin/cat").into()],
            attempt: 1,
            at_head: false,
            previous_peak: None,
        };
        drop(old_peer);
        let client = wait_for_child(
            &mut session,
            &mut signals,
            child,
            child_exit,
            job,
            &path,
            (&request, None),
        );
        tokio::pin!(client);
        let fake_daemon = async {
            let (socket, _) = listener.accept().await.expect("reconnecting client");
            let (read, mut writer) = socket.into_split();
            let mut reader = BufReader::new(read);
            let mut frame = Frame::default();
            let hello: ClientMessage = frame
                .read(&mut reader)
                .await
                .expect("hello read")
                .expect("hello");
            assert!(matches!(hello, ClientMessage::Hello { .. }));
            protocol::send(&mut writer, &DaemonMessage::Welcome { v: VERSION })
                .await
                .expect("welcome");
            let message: ClientMessage = frame
                .read(&mut reader)
                .await
                .expect("redeclaration read")
                .expect("redeclaration");
            assert!(
                matches!(message, ClientMessage::Redeclare(declaration) if declaration.pgid == Some(pgid))
            );
            (reader, writer, frame)
        };
        let (mut reader, _writer, mut frame) = tokio::select! {
            _ = &mut client => panic!("command exited before redeclaring"),
            peer = time::timeout(IO_TIMEOUT, fake_daemon) => peer.expect("recovery handshake"),
        };
        // Resume real time before waiting for the kernel to report EOF.
        time::pause();
        time::advance(DAEMON_RETRY).await;
        time::resume();
        let end: Option<ClientMessage> = tokio::select! {
            _ = &mut client => panic!("command exited during stalled recovery"),
            end = time::timeout(IO_TIMEOUT, frame.read(&mut reader)) => {
                end.expect("client closes the stalled recovery").expect("close stalled session")
            },
        };
        assert!(end.is_none());
        assert!(!ffi::child_has_exited(pgid).expect("check running command"));
        drop(input);
        let (status, _) = time::timeout(IO_TIMEOUT, client)
            .await
            .expect("command exits after stdin closes");
        assert!(matches!(status, AttemptStatus::Exited(0)));
    }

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
            "daemon did not respond, run maq service install"
        );
    }

    #[tokio::test]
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
        let mut waiting = Waiting {
            memory_request: Some(1),
            enqueue_order: None,
            requeued: false,
            accepted: false,
        };
        let wait = wait_for_grant(
            &mut session,
            &mut signals,
            &mut waiting,
            None,
            move |message| {
                reports.send(message).expect("report reader");
            },
        );
        let daemon = async {
            time::timeout(IO_TIMEOUT, async {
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
            })
            .await
            .expect("client reports the wait state");

            time::pause();
            time::timeout(2 * HEARTBEAT + IO_TIMEOUT, async {
                assert_eq!(
                    emitted.recv().await.as_deref(),
                    Some("still waiting: 60s elapsed, position 2")
                );
                assert_eq!(
                    emitted.recv().await.as_deref(),
                    Some("still waiting: 120s elapsed, position 2")
                );
            })
            .await
            .expect("client reports two heartbeats");
            time::resume();

            time::timeout(IO_TIMEOUT, async {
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
                protocol::send(&mut peer, &DaemonMessage::Grant { id: 1, nice: 0 })
                    .await
                    .expect("grant");
                assert_eq!(emitted.recv().await.as_deref(), Some("granted"));
            })
            .await
            .expect("client reports the grant");
        };
        let (result, ()) = tokio::join!(wait, daemon);
        assert!(matches!(result, Ok(WaitResult::Grant { id: 1, nice: 0 })));
    }
}
