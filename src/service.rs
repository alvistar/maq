use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output};

use crate::{cli, ffi};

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
    run_with(home, install, dry_run, |args| {
        Command::new("/bin/launchctl").args(args).output()
    })
}

fn run_with(
    home: &Path,
    install: bool,
    dry_run: bool,
    launch: impl Fn(&[&OsStr]) -> io::Result<Output>,
) -> io::Result<()> {
    let uid = ffi::effective_user();
    if uid == 0 {
        return Err(io::Error::other("service must run as the user"));
    }
    let support = cli::support_directory(home);
    fs::create_dir_all(&support)?;
    let _lock = ffi::lock_file(&support.join("service.lock"), true)
        .map_err(|error| io::Error::other(format!("cannot lock service: {error}")))?;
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
            if loaded(&launch, &service)? {
                launchctl(
                    &launch,
                    &[
                        OsStr::new("kickstart"),
                        OsStr::new("-k"),
                        OsStr::new(&service),
                    ],
                )?;
            } else {
                launchctl(
                    &launch,
                    &[
                        OsStr::new("bootstrap"),
                        OsStr::new(&domain),
                        plist.as_os_str(),
                    ],
                )?;
            }
        }
    } else {
        if !dry_run && loaded(&launch, &service)? {
            launchctl(&launch, &[OsStr::new("bootout"), OsStr::new(&service)])?;
        }
        match fs::remove_file(plist) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn loaded(launch: &impl Fn(&[&OsStr]) -> io::Result<Output>, service: &str) -> io::Result<bool> {
    let output = launch(&[OsStr::new("print"), OsStr::new(service)])?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(113) => Ok(false), // launchd's service-not-found error
        _ => Err(launch_error("print", &output)),
    }
}

fn launchctl(launch: &impl Fn(&[&OsStr]) -> io::Result<Output>, args: &[&OsStr]) -> io::Result<()> {
    let output = launch(args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(launch_error(&args[0].to_string_lossy(), &output))
    }
}

fn launch_error(operation: &str, output: &Output) -> io::Error {
    io::Error::other(format!(
        "launchctl {operation} ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn uninstall_waits_for_an_install_before_removing_its_plist() {
        fn exit(code: i32) -> Output {
            Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: vec![],
                stderr: vec![],
            }
        }
        let home = tempfile::tempdir().expect("test HOME");
        let loaded = AtomicBool::new(false);
        let (bootstrapping, bootstrap_started) = mpsc::channel();
        let (finish_install, finish_bootstrap) = mpsc::channel();
        let (uninstalling, uninstall_started) = mpsc::channel();
        let (checked, uninstall_checked) = mpsc::channel();
        thread::scope(|scope| {
            let home = home.path();
            let loaded = &loaded;
            let install = scope.spawn(move || {
                run_with(home, true, false, |args| match args[0].to_str() {
                    Some("print") => Ok(exit(113)),
                    Some("bootstrap") => {
                        bootstrapping.send(()).expect("started bootstrap notice");
                        finish_bootstrap.recv().expect("allow bootstrap");
                        loaded.store(true, Ordering::SeqCst);
                        Ok(exit(0))
                    }
                    operation => panic!("unexpected install operation {operation:?}"),
                })
            });
            bootstrap_started
                .recv_timeout(Duration::from_secs(3))
                .expect("install reached launchctl");
            let uninstall = scope.spawn(move || {
                uninstalling.send(()).expect("starting uninstall");
                run_with(home, false, false, |args| match args[0].to_str() {
                    Some("print") => {
                        let present = loaded.load(Ordering::SeqCst);
                        checked.send(()).expect("uninstall reached launchctl");
                        Ok(exit(if present { 0 } else { 113 }))
                    }
                    Some("bootout") => {
                        loaded.store(false, Ordering::SeqCst);
                        Ok(exit(0))
                    }
                    operation => panic!("unexpected uninstall operation {operation:?}"),
                })
            });
            uninstall_started
                .recv_timeout(Duration::from_secs(3))
                .expect("uninstall invoked");
            let checked_before_install_finished = uninstall_checked
                .recv_timeout(Duration::from_millis(200))
                .is_ok();
            finish_install.send(()).expect("finish install");
            install.join().expect("install thread").expect("install");
            uninstall
                .join()
                .expect("uninstall thread")
                .expect("uninstall");
            assert!(!checked_before_install_finished);
            assert!(!loaded.load(Ordering::SeqCst));
            assert!(!home.join("Library/LaunchAgents/maq.plist").exists());
        });
    }
}
