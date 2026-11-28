use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output};

use crate::ffi;

const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>maq</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/homebrew/bin/maq</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
"#;

pub(crate) fn run(home: &Path, install: bool, dry_run: bool) -> io::Result<()> {
    let uid = ffi::effective_user();
    if uid == 0 {
        return Err(io::Error::other("service must run as the user"));
    }
    let agents = home.join("Library/LaunchAgents");
    let plist = agents.join("maq.plist");
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/maq");

    if install {
        fs::create_dir_all(&agents)?;
        let mut staging = tempfile::NamedTempFile::new_in(&agents)?;
        staging.write_all(PLIST.as_bytes())?;
        staging.persist(&plist)?;
        if !dry_run {
            if loaded(&service)? {
                launchctl(&["kickstart", "-k", &service])?;
            } else {
                launchctl(&[
                    OsStr::new("bootstrap"),
                    OsStr::new(&domain),
                    plist.as_os_str(),
                ])?;
            }
        }
    } else {
        if !dry_run && loaded(&service)? {
            launchctl(&["bootout", &service])?;
        }
        match fs::remove_file(plist) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn loaded(service: &str) -> io::Result<bool> {
    let output = Command::new("/bin/launchctl")
        .args(["print", service])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(113) => Ok(false), // launchd's service-not-found error
        _ => Err(launch_error("print", &output)),
    }
}

fn launchctl<T: AsRef<OsStr>>(args: &[T]) -> io::Result<()> {
    let output = Command::new("/bin/launchctl").args(args).output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(launch_error(&args[0].as_ref().to_string_lossy(), &output))
    }
}

fn launch_error(operation: &str, output: &Output) -> io::Error {
    io::Error::other(format!(
        "launchctl {operation} ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}
