use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};

use crate::client::Signals;
use crate::config::Config;
use crate::ffi;
use crate::protocol::{self, ClientMessage, DaemonMessage, Frame, VERSION};
use crate::queue::{JobId, Queue, Replies};

enum Event {
    Message(JobId, ClientMessage, Replies),
    Closed(JobId),
}

struct SocketFile(PathBuf);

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
    let listener = UnixListener::bind(path)?;
    let _socket = SocketFile(path.to_path_buf());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let queue = Queue::new(config, ffi::physical_ram()?);
    let anchor = SystemTime::now();
    let elapsed = Instant::now();
    serve(listener, queue, || anchor + elapsed.elapsed(), signals).await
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
                match event {
                    Event::Closed(id) | Event::Message(id, ClientMessage::Cancel, _) => queue.disconnected(id),
                    Event::Message(id, ClientMessage::Request(request), replies) => {
                        queue.request(id, request, replies, now());
                    }
                    Event::Message(id, ClientMessage::Started { pgid }, _) => queue.started(id, pgid),
                    Event::Message(id, ClientMessage::Done { .. }, _) => queue.done(id),
                    Event::Message(_, ClientMessage::Status, replies) => {
                        let _ = replies.try_send(DaemonMessage::Status { jobs: queue.status(now()) });
                    }
                    Event::Message(_, ClientMessage::Hello { .. }, _) => {}
                }
                queue.admit(now());
            }
            _ = tick.tick() => {
                queue.reap_orphans(ffi::group_exists);
                queue.admit(now());
            }
        }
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
    match frame.read(&mut reader).await? {
        Some(ClientMessage::Hello { v: VERSION }) => {
            protocol::send(&mut write, &DaemonMessage::Welcome { v: VERSION }).await?;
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
    }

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
                    for job in jobs {
                        protocol::send(&mut write, &DaemonMessage::Status { jobs: vec![job] }).await?;
                    }
                    protocol::send(&mut write, &DaemonMessage::StatusEnd).await?;
                }
                message => protocol::send(&mut write, &message).await?,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::validate_daemon_user;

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
}
