#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of_val;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::protocol::STARTED_PREFIX;

fn zero(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn physical_ram() -> io::Result<u64> {
    let mut bytes = 0u64;
    let mut len = size_of_val(&bytes);
    // SAFETY: the sysctl name is null-terminated and the result buffer is writable.
    zero(unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    })?;
    if len == size_of_val(&bytes) && bytes > 0 {
        Ok(bytes)
    } else {
        Err(io::Error::other("hw.memsize did not return physical RAM"))
    }
}

pub(crate) fn private_socket_umask() {
    // SAFETY: daemon startup owns its process-wide umask and never starts child commands.
    unsafe { libc::umask(0o077) };
}

pub(crate) fn peer_is_user(socket: &impl AsRawFd, user: libc::uid_t) -> io::Result<bool> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: both output pointers are valid and socket remains open for the call.
    zero(unsafe { libc::getpeereid(socket.as_raw_fd(), &raw mut uid, &raw mut gid) })?;
    Ok(uid == user)
}

pub(crate) fn effective_user() -> libc::uid_t {
    // SAFETY: the effective UID query has no preconditions.
    unsafe { libc::geteuid() }
}

pub(crate) fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid process group",
        ));
    }
    // SAFETY: a positive pgid targets exactly one group, with normal kernel permission checks.
    zero(unsafe { libc::killpg(pgid, signal) })
}

pub(crate) fn group_exists(pgid: i32) -> bool {
    // On an uncertain observation, keep the reservation.
    !matches!(signal_group(pgid, 0), Err(error) if error.raw_os_error() == Some(libc::ESRCH))
}

pub(crate) struct Foreground {
    tty: File,
    parent: i32,
}

impl Foreground {
    pub(crate) fn capture() -> Option<Self> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        // SAFETY: tty is a live file descriptor and getpgrp has no preconditions.
        let (foreground, parent) = unsafe { (libc::tcgetpgrp(tty.as_raw_fd()), libc::getpgrp()) };
        (foreground == parent).then_some(Self { tty, parent })
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = set_foreground(self.tty.as_raw_fd(), self.parent);
    }
}

fn set_foreground(tty: RawFd, pgid: i32) -> io::Result<()> {
    // SAFETY: all pointers refer to stack-backed sigsets. Mask only the calling thread.
    unsafe {
        let mut signals: libc::sigset_t = 0;
        let mut previous: libc::sigset_t = 0;
        zero(libc::sigemptyset(&raw mut signals))?;
        zero(libc::sigaddset(&raw mut signals, libc::SIGTTOU))?;
        let result = libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, &raw mut previous);
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        let result = zero(libc::tcsetpgrp(tty, pgid));
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut());
        result
    }
}

pub(crate) fn prepare_command(
    command: &mut Command,
    foreground: Option<&Foreground>,
    socket: RawFd,
    nice: u8,
) {
    command.process_group(0);
    let tty = foreground.map(|terminal| terminal.tty.as_raw_fd());
    // SAFETY: the closure runs after fork, using only stack data and async-signal-safe
    // calls. Its caller keeps the socket and optional terminal open through spawn.
    unsafe {
        command.pre_exec(move || {
            if nice > 0 {
                zero(libc::setpriority(libc::PRIO_PROCESS, 0, i32::from(nice)))?;
            }
            let pgid = libc::getpid();
            if let Some(tty) = tty {
                set_foreground(tty, pgid)?;
            }
            announce_started(socket, pgid)
        });
    }
}

fn announce_started(socket: RawFd, pgid: i32) -> io::Result<()> {
    // Announce from the child before exec: EOF before this frame means no command ran.
    // No allocation or shared runtime state may be used after fork.
    let mut frame = [0u8; STARTED_PREFIX.len() + 10 + 2];
    frame[..STARTED_PREFIX.len()].copy_from_slice(STARTED_PREFIX);
    let mut number = pgid.unsigned_abs();
    let mut reversed = [0u8; 10];
    let mut count = 0;
    while number > 0 {
        reversed[count] = b'0' + u8::try_from(number % 10).unwrap_or_default();
        number /= 10;
        count += 1;
    }
    let end = STARTED_PREFIX.len() + count;
    for (index, digit) in reversed[..count].iter().rev().enumerate() {
        frame[STARTED_PREFIX.len() + index] = *digit;
    }
    frame[end..end + 2].copy_from_slice(b"}\n");
    let frame = &frame[..end + 2];
    // SAFETY: frame is initialized and socket is open across the fork.
    let sent = unsafe {
        libc::send(
            socket,
            frame.as_ptr().cast(),
            frame.len(),
            libc::MSG_NOSIGNAL,
        )
    };
    if sent == isize::try_from(frame.len()).unwrap_or_default() {
        Ok(())
    } else if sent < 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::Error::from_raw_os_error(libc::EIO))
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_user, peer_is_user};
    use std::os::unix::net::UnixStream;

    #[test]
    fn peer_credential_must_match_the_daemon_uid() {
        let (server, _client) = UnixStream::pair().expect("socket pair");
        let current = effective_user();
        assert!(peer_is_user(&server, current).expect("same-user credentials"));
        assert!(!peer_is_user(&server, current ^ 1).expect("different-user credentials"));
    }
}
