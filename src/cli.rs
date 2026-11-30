use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::config::{GIB, MIB, Profile};

/// A machine-wide queue for long commands: it admits each job by its declared memory and
/// the Mac's memory pressure, freezes the newest jobs under pressure, and kills one only at
/// the cliff.
#[derive(Parser)]
#[command(name = "maq", version)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Queue a command, run it when the queue grants it, and exit with its code.
    Run {
        /// The memory request: an integer and a unit, G or M (6G, 512M).
        #[arg(long, value_name = "SIZE", value_parser = memory_arg)]
        mem: Option<u64>,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        argv: Vec<OsString>,
    },
    /// Show the queue: waiting, running and frozen jobs.
    Status {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Install or uninstall the per-user launchd service that runs the daemon.
    Service {
        #[command(subcommand)]
        operation: Service,
    },
    /// Run the daemon in the foreground (the launchd service runs this).
    Daemon {
        /// The profile; it wins over the config's `profile` key.
        #[arg(long, value_enum)]
        profile: Option<Profile>,
        /// The log file the daemon caps; it wins over the config's `log_file` key.
        #[arg(long, value_name = "PATH", value_parser = log_arg)]
        log: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum Service {
    /// Write the plist and (re)load the service.
    Install {
        /// The daemon's log file, absolute or under ~/; it wins over the config's `log_file`.
        #[arg(long, value_name = "PATH", value_parser = log_arg)]
        log: Option<PathBuf>,
        /// Delete the log at a path the new plist no longer names, without asking.
        #[arg(long)]
        purge: bool,
    },
    /// Unload the service and remove the plist.
    Uninstall {
        /// Delete the daemon's log too, without asking.
        #[arg(long)]
        purge: bool,
    },
}

/// What the command line asks for, or the text and exit code to end with: help and version
/// go to stdout with 0, a usage error to stderr with 125.
pub(crate) fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Action, clap::Error> {
    Cli::try_parse_from(std::iter::once(OsString::from("maq")).chain(arguments))
        .map(|cli| cli.action)
}

fn log_arg(arg: &str) -> Result<PathBuf, &'static str> {
    crate::config::log_file_form(arg)
}

fn memory_arg(arg: &str) -> Result<u64, &'static str> {
    parse_memory(arg.as_ref()).ok_or("expected an integer followed by G or M")
}

pub(crate) fn parse_memory(arg: &OsStr) -> Option<u64> {
    let (unit, digits) = arg.as_encoded_bytes().split_last()?;
    let multiplier = match unit {
        b'G' => GIB,
        b'M' => MIB,
        _ => return None,
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number: u64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    number.checked_mul(multiplier)
}

pub(crate) fn memory(bytes: u64) -> String {
    if bytes == 0 || bytes.is_multiple_of(GIB) {
        format!("{}G", bytes / GIB)
    } else if bytes.is_multiple_of(MIB) {
        format!("{}M", bytes / MIB)
    } else {
        format!("{bytes}B")
    }
}

pub(crate) fn diagnostic(message: impl Display) {
    let mut stderr = io::stderr().lock();
    for line in message.to_string().lines() {
        let _ = writeln!(stderr, "maq: {line}");
    }
}

/// Asks on the terminal whether to delete a log maq no longer writes; `None` without a terminal.
pub(crate) fn confirm_delete(log: &std::path::Path) -> Option<bool> {
    use std::io::{BufRead as _, IsTerminal as _};
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return None;
    }
    eprint!(
        "maq: delete the daemon's old log {} and {}.1? [y/N] ",
        log.display(),
        log.display()
    );
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer).ok()?;
    Some(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

pub(crate) fn socket_path() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("MAQ_SOCKET") {
        return Ok(PathBuf::from(path));
    }
    Ok(application_support()?.join("maq.sock"))
}

pub(crate) fn home() -> io::Result<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is required"))
}

pub(crate) fn application_support() -> io::Result<PathBuf> {
    Ok(support_directory(&home()?))
}

pub(crate) fn support_directory(home: &std::path::Path) -> PathBuf {
    home.join("Library/Application Support/maq")
}
