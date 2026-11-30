//! The daemon's log file: launchd opens it as stderr (`StandardErrorPath`, see `service`).

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli::diagnostic;

/// UTC wall-clock time to the millisecond, so a line in the file can measure a margin.
pub(crate) fn stamp(at: SystemTime) -> String {
    let since = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since.as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let of_day = seconds % 86_400;
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
        since.subsec_millis()
    )
}

/// The diagnostics writer: each message goes to stderr, and stderr stays under `limit` when it
/// is the service's log file.
pub(crate) struct Writer {
    stderr: Option<File>,
    path: Option<PathBuf>,
    limit: u64,
}

impl Writer {
    pub(crate) fn new(path: Option<PathBuf>, limit: u64) -> Self {
        let stderr = io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(File::from);
        Self {
            stderr,
            path,
            limit,
        }
    }

    pub(crate) fn write(&self, message: impl std::fmt::Display) {
        diagnostic(message);
        if let (Some(stderr), Some(path)) = (&self.stderr, &self.path)
            && let Err(error) = cap(stderr, path, self.limit)
        {
            diagnostic(format_args!(
                "{} could not cap {}: {error}",
                stamp(SystemTime::now()),
                path.display()
            ));
        }
    }
}

/// Writes the error that stopped the daemon to `path`, the log the plist names. launchd
/// restarts a failing daemon again and again, so this line goes through the cap as well.
pub(crate) fn startup_failure(error: &io::Error, path: Option<PathBuf>) {
    let at = stamp(SystemTime::now());
    let lines: Vec<_> = error
        .to_string()
        .lines()
        .map(|line| format!("{at} {line}"))
        .collect();
    Writer::new(path, crate::config::Config::default().log_max_size).write(lines.join("\n"));
}

/// The file that holds a log's tail after a cap: `<log>.1`, whatever the log's name.
pub(crate) fn previous_file(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// When `stderr` is the file at `path` and has grown past `limit`, copy its last `limit` bytes
/// from a line start to `<path>.1` and truncate it in place. launchd opened it in append mode,
/// so the next write lands at offset 0 and no reopen is needed; a rename would leave the daemon
/// writing to the old inode.
pub(crate) fn cap(stderr: &File, path: &Path, limit: u64) -> io::Result<bool> {
    let open = stderr.metadata()?;
    let named = match fs::metadata(path) {
        Ok(named) => named,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !open.is_file() || open.dev() != named.dev() || open.ino() != named.ino() {
        return Ok(false);
    }
    if open.len() <= limit {
        return Ok(false);
    }
    let mut reader = File::open(path)?;
    let start = open.len() - limit;
    reader.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    reader.take(limit).read_to_end(&mut tail)?;
    if start > 0 {
        let first = tail
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        tail.drain(..first);
    }
    let directory = path.parent().unwrap_or(Path::new("."));
    let mut previous = tempfile::NamedTempFile::new_in(directory)?;
    previous.write_all(&tail)?;
    previous.persist(previous_file(path))?;
    stderr.set_len(0)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::time::Duration;

    #[test]
    fn stamps_lines_with_utc_wall_clock_time_to_the_millisecond() {
        let at = |seconds, millis| {
            SystemTime::UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(millis)
        };
        assert_eq!(stamp(at(1_764_496_800, 250)), "2025-11-30T10:00:00.250Z");
        assert_eq!(stamp(at(951_782_400, 7)), "2000-02-29T00:00:00.007Z");
        assert_eq!(stamp(at(0, 0)), "1970-01-01T00:00:00.000Z");
    }

    fn append(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open log")
    }

    #[test]
    fn past_the_cap_the_log_moves_to_its_previous_file_and_restarts_in_place() {
        let dir = tempfile::tempdir().expect("log directory");
        let path = dir.path().join("daemon.log");
        let mut log = append(&path);
        log.write_all(b"old line one\nold line two\n")
            .expect("write");
        assert!(!cap(&log, &path, 100).expect("under the cap"));
        log.write_all(&[b'x'; 100]).expect("write past the cap");
        log.write_all(b"\nlast old line\n").expect("write");
        assert!(cap(&log, &path, 100).expect("over the cap"));
        let previous = fs::read_to_string(previous_file(&path)).expect("previous log");
        assert!(previous.len() <= 100, "{previous}");
        assert!(previous.ends_with("last old line\n"), "{previous}");
        assert!(!previous.contains("old line one"), "{previous}");
        log.write_all(b"new line\n").expect("write after the cap");
        // Append mode puts the next write at the start of the truncated file: no hole.
        assert_eq!(fs::read_to_string(&path).expect("log"), "new line\n");
    }

    #[test]
    fn the_cap_leaves_a_stderr_that_is_not_the_log_file_alone() {
        let dir = tempfile::tempdir().expect("log directory");
        let path = dir.path().join("daemon.log");
        let mut other = append(&dir.path().join("terminal"));
        other.write_all(&[b'x'; 200]).expect("write");
        assert!(!cap(&other, &path, 100).expect("not the log"));
        assert_eq!(other.metadata().expect("metadata").len(), 200);
        assert!(!previous_file(&path).exists());
    }

    #[test]
    fn the_previous_file_appends_1_to_any_log_name() {
        for name in ["maq.txt", "maq"] {
            let dir = tempfile::tempdir().expect("log directory");
            let path = dir.path().join(name);
            let mut log = append(&path);
            log.write_all(&[b'x'; 200]).expect("write past the cap");
            assert!(cap(&log, &path, 100).expect("over the cap"));
            assert!(dir.path().join(format!("{name}.1")).exists(), "{name}");
        }
    }
}
