use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;

use crate::config::{GIB, MIB};

pub(crate) enum Action {
    Run {
        mem: Option<u64>,
        argv: Vec<OsString>,
    },
    Status {
        json: bool,
    },
    Daemon {
        profile: Option<String>,
    },
    Service {
        install: bool,
    },
}

pub(crate) fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Action, &'static str> {
    let mut args = arguments.into_iter();
    match args.next().as_deref().and_then(OsStr::to_str) {
        Some("run") => {
            let mut separator = args.next();
            let mem = if separator.as_deref() == Some(OsStr::new("--mem")) {
                let mem = args
                    .next()
                    .and_then(|arg| parse_memory(&arg))
                    .ok_or("--mem requires an integer followed by G or M")?;
                separator = args.next();
                Some(mem)
            } else {
                None
            };
            if separator.as_deref() != Some(OsStr::new("--")) {
                return Err("usage: maq run [--mem <n>G|<n>M] -- <command> [args…]");
            }
            let command: Vec<_> = args.collect();
            if command.is_empty() {
                return Err("missing command after --");
            }
            Ok(Action::Run { mem, argv: command })
        }
        Some("status") => match (args.next(), args.next()) {
            (None, None) => Ok(Action::Status { json: false }),
            (Some(flag), None) if flag == "--json" => Ok(Action::Status { json: true }),
            _ => Err("usage: maq status [--json]"),
        },
        Some("daemon") => match (args.next(), args.next(), args.next()) {
            (None, None, None) => Ok(Action::Daemon { profile: None }),
            (Some(flag), Some(name), None) if flag == "--profile" => name
                .into_string()
                .map(|name| Action::Daemon {
                    profile: Some(name),
                })
                .map_err(|_| "--profile requires a profile name"),
            _ => Err("usage: maq daemon [--profile cautious|balanced|packed]"),
        },
        Some("service") => match (args.next(), args.next()) {
            (Some(operation), None) if operation == "install" => {
                Ok(Action::Service { install: true })
            }
            (Some(operation), None) if operation == "uninstall" => {
                Ok(Action::Service { install: false })
            }
            _ => Err("usage: maq service install | uninstall"),
        },
        _ => Err("usage: maq <run|status|service|daemon>"),
    }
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
