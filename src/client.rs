use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::{Duration, SystemTime};

use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::{self, Instant};

use crate::cli::{diagnostic, memory};
use crate::ffi;
use crate::protocol::{
    self, ClientMessage, DaemonMessage, Frame, JobStatus, Reason, Request, State, VERSION,
};

const SETUP_ERROR: i32 = 125;
const DAEMON_RETRY: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(60);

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
            DaemonMessage::Refused { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::other(
                "protocol version refused, run maq service install",
            )),
        }
    }

    async fn send(&mut self, message: &ClientMessage) -> io::Result<()> {
        protocol::send(&mut self.writer, message).await
    }

    async fn receive(&mut self) -> io::Result<DaemonMessage> {
        self.frame
            .read(&mut self.reader)
            .await?
            .ok_or_else(|| io::Error::other("daemon disconnected, run maq service install"))
    }
}

async fn connect(path: &Path) -> io::Result<UnixStream> {
    let deadline = Instant::now() + DAEMON_RETRY;
    loop {
        match UnixStream::connect(path).await {
            Ok(socket) => return Ok(socket),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => return Err(error),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::other(
                "daemon not running, run maq service install",
            ));
        }
        time::sleep_until(deadline.min(now + Duration::from_millis(100))).await;
    }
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
    let mut session = tokio::select! {
        biased;
        sig = signals.recv() => return Ok(128 + sig),
        connected = async { Session::hello(connect(path).await?).await } => connected?,
    };
    let now = SystemTime::now();
    let request = ClientMessage::Request(Request {
        mem,
        enqueued_at: protocol::timestamp(now),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        argv: argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        attempt: 1,
        at_head: false,
    });
    tokio::select! {
        biased;
        // The connection closes on return, discarding any incomplete request frame.
        sig = signals.recv() => return Ok(128 + sig),
        sent = session.send(&request) => sent?,
    }

    let (id, nice) =
        match wait_for_grant(&mut session, &mut signals, mem.is_none(), diagnostic).await? {
            WaitResult::Grant { id, nice } => (id, nice),
            WaitResult::Cancelled(sig) => return Ok(128 + sig),
        };
    let code = run_granted(&session, &mut signals, argv, id, nice).await;
    // A broken connection cannot change the command's exit status.
    let _ = session
        .send(&ClientMessage::Done {
            exit: code,
            peak: 0,
        })
        .await;
    Ok(code)
}

enum WaitResult {
    Grant { id: u64, nice: u8 },
    Cancelled(i32),
}

async fn wait_for_grant(
    session: &mut Session,
    signals: &mut Signals,
    default: bool,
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
                    if default { report(format!("no --mem specified, requesting {}", memory(mem))); }
                }
                DaemonMessage::State { state: State::Waiting, reason, position: current, need, free } => {
                    position = Some(current);
                    let label = match reason {
                        Reason::Memory => format!("waiting for memory: need {}, {} free in budget",
                            memory(need), memory(free)),
                        Reason::Head => "waiting behind the head".into(),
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
                DaemonMessage::Refused { message } => return Err(io::Error::other(message)),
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

async fn run_granted(
    session: &Session,
    signals: &mut Signals,
    argv: &[OsString],
    id: u64,
    nice: u8,
) -> i32 {
    let foreground = ffi::Foreground::capture();
    let mut command = command(argv);
    command.env("MAQ_JOB", id.to_string());
    ffi::prepare_command(
        &mut command,
        foreground.as_ref(),
        session.writer.as_ref().as_raw_fd(),
        nice,
    );
    let mut child = match tokio::process::Command::from(command).spawn() {
        Ok(child) => child,
        Err(error) => return exec_error(&error),
    };
    let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
    let mut exiting = false;
    loop {
        tokio::select! {
            biased;
            result = child.wait() => return match result {
                Ok(status) => exit_code(status),
                Err(error) => { diagnostic(error); SETUP_ERROR }
            },
            sig = signals.recv() => {
                if let Some(pgid) = pgid {
                    let _ = ffi::signal_group(pgid, if exiting { libc::SIGKILL } else { sig });
                }
                exiting = true;
            }
        }
    }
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
        State::Orphan => "orphan",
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
        let error = connect(Path::new("/nonexistent/maq-test-retry.sock"))
            .await
            .expect_err("no socket");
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
        let wait = wait_for_grant(&mut session, &mut signals, false, move |message| {
            reports.send(message).expect("report reader");
        });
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
