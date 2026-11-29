#![allow(unsafe_code)]

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use crate::measurement::{CliffCounters, CounterReader, JobUsage, Pressure, PressureLevel};
use crate::protocol::STARTED_PREFIX;

unsafe extern "C" {
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

fn zero(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn lock_file(path: &std::path::Path, blocking: bool) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    let flags = if blocking {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    loop {
        // SAFETY: file owns a valid descriptor for the lifetime of the guard.
        match zero(unsafe { libc::flock(file.as_raw_fd(), flags) }) {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn monotonic_epoch() -> io::Result<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: now is valid storage for the machine-wide monotonic clock reading.
    zero(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &raw mut now) })?;
    let seconds = u64::try_from(now.tv_sec).map_err(io::Error::other)?;
    let nanos = u64::try_from(now.tv_nsec).map_err(io::Error::other)?;
    Ok(seconds.saturating_mul(1_000_000_000).saturating_add(nanos))
}

/// The clock `maq daemon` and `maq run` both read for an authorization's expiry: the machine-wide
/// monotonic clock. Tests freeze it at zero, so an in-process daemon and client agree.
pub(crate) fn shared_clock() -> Option<u64> {
    if cfg!(test) {
        Some(0)
    } else {
        monotonic_epoch().ok()
    }
}

pub(crate) fn physical_ram() -> io::Result<u64> {
    // SAFETY: hw.memsize is a uint64_t sysctl.
    let bytes = unsafe { sysctl::<u64>(c"hw.memsize") }?;
    if bytes > 0 {
        Ok(bytes)
    } else {
        Err(io::Error::other("hw.memsize did not return physical RAM"))
    }
}

// T must be the C representation of this sysctl, with every bit pattern valid.
unsafe fn sysctl<T>(name: &CStr) -> io::Result<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>();
    // SAFETY: the name is null-terminated and the buffer holds len bytes.
    zero(unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    })?;
    if len == size_of::<T>() {
        // SAFETY: the caller guarantees this sysctl returns a valid T.
        Ok(unsafe { value.assume_init() })
    } else {
        Err(io::Error::other(format!("{name:?} returned {len} bytes")))
    }
}

pub(crate) struct MacCounters;

impl CounterReader for MacCounters {
    #[allow(
        deprecated,
        reason = "use the Apple Mach ABI already available in libc"
    )]
    fn pressure(&self) -> io::Result<Pressure> {
        let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: the buffer holds count Mach integers. Release the acquired send right.
        let result = unsafe {
            let host = libc::mach_host_self();
            let result = libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                stats.as_mut_ptr().cast(),
                &raw mut count,
            );
            mach_port_deallocate(libc::mach_task_self(), host);
            result
        };
        let compressor_offset = std::mem::offset_of!(libc::vm_statistics64, compressor_page_count);
        if result != libc::KERN_SUCCESS
            || count as usize * size_of::<libc::integer_t>() < compressor_offset + size_of::<u32>()
        {
            return Err(io::Error::other(format!(
                "host_statistics64 returned Mach status {result} and {count} integers"
            )));
        }
        // SAFETY: all fields are integers and any unreturned tail is initialized to zero.
        let stats = unsafe { stats.assume_init() };
        Ok(Pressure {
            // Darwin's free_count already includes speculative pages.
            noncompressed_pages: u64::from(stats.free_count)
                + u64::from(stats.active_count)
                + u64::from(stats.inactive_count),
            compressor_pages: stats.compressor_page_count,
            // SAFETY: the pressure level sysctl returns a C int.
            level: match unsafe { sysctl::<i32>(c"kern.memorystatus_vm_pressure_level") }? {
                1 => PressureLevel::Normal,
                2 => PressureLevel::Warning,
                4 => PressureLevel::Critical,
                _ => PressureLevel::Unknown,
            },
        })
    }

    fn job_usage(&self, pgid: i32) -> io::Result<JobUsage> {
        let mut footprint: u64 = 0;
        let mut cpu_ticks: u64 = 0;
        for pid in group_pids(pgid)? {
            if !in_group(pid, pgid) {
                continue;
            }
            // SAFETY: libproc writes the fixed-size V0 C record to an aligned buffer.
            let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
            let result = zero(unsafe {
                libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, usage.as_mut_ptr().cast())
            });
            if !in_group(pid, pgid) {
                continue;
            }
            result?;
            // SAFETY: a successful V0 call initialized the entire record.
            let usage = unsafe { usage.assume_init() };
            if usage.ri_proc_exit_abstime == 0 {
                footprint = footprint.saturating_add(usage.ri_phys_footprint);
            }
            cpu_ticks = cpu_ticks
                .saturating_add(usage.ri_user_time)
                .saturating_add(usage.ri_system_time);
        }
        Ok(JobUsage {
            footprint,
            cpu_seconds: cpu_seconds(cpu_ticks)?,
        })
    }

    fn cliff(&self) -> io::Result<CliffCounters> {
        // SAFETY: the compressor sysctls return unsigned 32-bit counters and swapusage
        // returns a C xsw_usage. Use separate sysctls so limits can change between ticks.
        unsafe {
            let swap = sysctl::<libc::xsw_usage>(c"vm.swapusage")?;
            let mut disk = std::mem::MaybeUninit::<libc::statfs>::uninit();
            zero(libc::statfs(
                c"/System/Volumes/VM".as_ptr(),
                disk.as_mut_ptr(),
            ))?;
            let disk = disk.assume_init();
            Ok(CliffCounters {
                segments: u64::from(sysctl::<u32>(c"vm.compressor.segment.total")?),
                segment_limit: u64::from(sysctl::<u32>(c"vm.compressor.segment.limit")?),
                compressed_pages: u64::from(sysctl::<u32>(
                    c"vm.compressor_segment_pages_compressed",
                )?),
                compressed_page_limit: u64::from(sysctl::<u32>(
                    c"vm.compressor_segment_pages_compressed_limit",
                )?),
                swap_total_bytes: swap.xsu_total,
                swap_used_bytes: swap.xsu_used,
                swap_free_bytes: swap.xsu_avail,
                vm_disk_free_bytes: disk.f_bavail.saturating_mul(u64::from(disk.f_bsize)),
            })
        }
    }
}

#[allow(
    deprecated,
    reason = "use the Apple Mach ABI already available in libc"
)]
fn cpu_seconds(ticks: u64) -> io::Result<f64> {
    let mut timebase = [0u32; 2];
    // SAFETY: Mach's writable timebase record is a numerator and denominator, both u32.
    let result = unsafe { libc::mach_timebase_info(timebase.as_mut_ptr().cast()) };
    let [numerator, denominator] = timebase;
    if result != libc::KERN_SUCCESS || denominator == 0 {
        return Err(io::Error::other(format!(
            "mach_timebase_info returned Mach status {result}"
        )));
    }
    // proc_pid_rusage returns Mach ticks, which are not nanoseconds on Apple Silicon.
    let nanos = u128::from(ticks) * u128::from(numerator) / u128::from(denominator);
    Ok(Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX)).as_secs_f64())
}

fn in_group(pid: i32, expected_group: i32) -> bool {
    const INCLUDE_ZOMBIES: u64 = 1;
    // SAFETY: getpgid queries a positive pid without modifying a process.
    let group = unsafe { libc::getpgid(pid) };
    if group != -1 {
        return group == expected_group;
    }

    // getpgid omits zombies, but libproc can still verify their membership and CPU time.
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
    let len = i32::try_from(size_of::<libc::proc_bsdshortinfo>()).expect("small C record");
    // SAFETY: the BSD short info flavor writes at most len bytes to the C record.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            INCLUDE_ZOMBIES,
            info.as_mut_ptr().cast(),
            len,
        )
    };
    if read != len {
        return false;
    }
    // SAFETY: the kernel returned the full initialized record for this process.
    let info = unsafe { info.assume_init() };
    u32::try_from(expected_group).is_ok_and(|group| info.pbsi_pgid == group)
}

fn group_pids(pgid: i32) -> io::Result<Vec<i32>> {
    // Darwin's <sys/proc_info.h>. The kernel filters the list by pgid.
    const PROC_PGRP_ONLY: u32 = 2;
    let group = u32::try_from(pgid)
        .ok()
        .filter(|&id| id > 1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid process group"))?;
    // SAFETY: a null buffer requests the kernel's size estimate in bytes.
    let mut bytes = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group, std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    loop {
        let capacity = usize::try_from(bytes).map_err(io::Error::other)? / size_of::<i32>();
        let mut pids = vec![0i32; capacity];
        // SAFETY: the kernel's size estimate is in whole pids, and the buffer holds bytes.
        // libproc returns zero for both a vanished group and an error; clear errno first.
        let count = unsafe {
            *libc::__error() = 0;
            libc::proc_listpids(PROC_PGRP_ONLY, group, pids.as_mut_ptr().cast(), bytes)
        };
        if count <= 0 {
            let error = io::Error::last_os_error();
            return if count == 0 && error.raw_os_error() == Some(0) {
                Ok(Vec::new())
            } else {
                Err(error)
            };
        }
        if count < bytes {
            pids.truncate(usize::try_from(count).map_err(io::Error::other)? / size_of::<i32>());
            return Ok(pids);
        }
        // A full buffer can mean the group grew between the size query and the read.
        bytes = bytes
            .checked_mul(2)
            .ok_or_else(|| io::Error::other("process group list too large"))?;
    }
}

pub(crate) fn group_has_live_members(pgid: i32) -> io::Result<bool> {
    let members = group_pids(pgid)?;
    for &pid in members.iter().filter(|&&pid| pid != pgid) {
        // SAFETY: getpgid only queries the live process named by the PID.
        let group = unsafe { libc::getpgid(pid) };
        if group == pgid {
            return Ok(true);
        }
        if group == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
    }
    // Check whether another member appeared while the original list was inspected.
    // Zombies can appear in both snapshots but getpgid does not report them as live.
    Ok(group_pids(pgid)? != members)
}

pub(crate) fn child_has_exited(pid: i32) -> io::Result<bool> {
    // Darwin <sys/signal.h> values, not yet exposed by libc on macOS.
    const CLD_EXITED: libc::c_int = 1;
    const CLD_KILLED: libc::c_int = 2;
    const CLD_DUMPED: libc::c_int = 3;
    let id = u32::try_from(pid).map_err(io::Error::other)?;
    let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: pid identifies our child and status is writable. WNOWAIT leaves it
    // available for the usual wait and for reading its final resource usage.
    zero(unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            status.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    })?;
    // SAFETY: waitid populated the exit status or left the zeroed record untouched.
    let status = unsafe { status.assume_init() };
    // Darwin can return the child's PID with CLD_STOPPED even with WEXITED.
    // A stopped group still needs its client to receive and deliver SIGCONT.
    Ok(
        matches!(status.si_code, CLD_EXITED | CLD_KILLED | CLD_DUMPED)
            && unsafe { status.si_pid() } == pid,
    )
}

pub(crate) fn process_peak(pid: i32) -> io::Result<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // SAFETY: libproc writes a V4 record to this aligned, writable buffer.
    zero(unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) })?;
    // SAFETY: the successful call initialized the entire V4 record.
    Ok(unsafe { usage.assume_init() }.ri_lifetime_max_phys_footprint)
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

fn mask_tty_stop() -> io::Result<libc::sigset_t> {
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
        Ok(previous)
    }
}

pub(crate) fn allow_background_tty_output() -> io::Result<()> {
    mask_tty_stop().map(|_| ())
}

fn set_foreground(tty: RawFd, pgid: i32) -> io::Result<()> {
    let previous = mask_tty_stop()?;
    // SAFETY: restore this thread's original mask after using a live terminal descriptor.
    unsafe {
        let result = zero(libc::tcsetpgrp(tty, pgid));
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut());
        result
    }
}

// The pre-exec trampoline propagates an integer errno to the parent.
// Keep announcement failures outside the range reported by Darwin exec.
const START_ANNOUNCEMENT_FAILED: i32 = i32::MAX;

pub(crate) fn start_announcement_failed(error: &io::Error) -> bool {
    error.raw_os_error() == Some(START_ANNOUNCEMENT_FAILED)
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
                .map_err(|_| io::Error::from_raw_os_error(START_ANNOUNCEMENT_FAILED))
        });
    }
}

fn announce_started(socket: RawFd, pgid: i32) -> io::Result<()> {
    // Announce from the child before exec: EOF before this frame means no command ran.
    // No allocation or shared runtime state may be used after fork.
    const SUFFIX: &[u8] = b",\"control\":true,\"cliff_control\":true}\n";
    let mut frame = [0u8; STARTED_PREFIX.len() + 10 + SUFFIX.len()];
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
    frame[end..end + SUFFIX.len()].copy_from_slice(SUFFIX);
    let frame = &frame[..end + SUFFIX.len()];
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
