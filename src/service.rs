use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

use crate::{cli, ffi};

/// What `maq service` does; `log` is the daemon's log file, already absolute.
/// `purge` deletes a log the service no longer writes without asking.
pub(crate) enum Operation {
    Install { log: PathBuf, purge: bool },
    Uninstall { purge: bool },
}

/// Answers "delete these logs?": `None` when nobody can answer (no terminal).
pub(crate) type Confirm<'a> = &'a dyn Fn(&Path) -> Option<bool>;

/// The plist names the log twice: as stderr for launchd and as `--log` for the daemon's cap.
fn agent_plist(log: &Path) -> String {
    let log = escape(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>maq</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/homebrew/bin/maq</string>
        <string>daemon</string>
        <string>--log</string>
        <string>{log}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The log file an installed plist names, if any.
fn installed_log(plist: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(plist).ok()?;
    let (_, rest) = text.split_once("<key>StandardErrorPath</key>")?;
    let (_, rest) = rest.split_once("<string>")?;
    let (log, _) = rest.split_once("</string>")?;
    Some(PathBuf::from(unescape(log)))
}

/// The log and its capped tail.
fn log_files(log: &Path) -> [PathBuf; 2] {
    [log.to_path_buf(), crate::log::previous_file(log)]
}

/// Deletes a log maq no longer writes, with `--purge` or on a yes; otherwise says where it stays.
/// It runs after launchd took the new plist, so a failure here is a warning, not the outcome.
fn retire_logs(log: &Path, purge: bool, confirm: Confirm) {
    let present: Vec<_> = log_files(log)
        .into_iter()
        .filter(|file| file.exists())
        .collect();
    if present.is_empty() {
        return;
    }
    if purge || confirm(log) == Some(true) {
        for file in present {
            if let Err(error) = fs::remove_file(&file) {
                cli::diagnostic(format_args!("could not delete {}: {error}", file.display()));
            }
        }
    } else {
        cli::diagnostic(format_args!(
            "the daemon's old log stays at {}",
            log.display()
        ));
    }
}

pub(crate) fn run(
    home: &Path,
    operation: &Operation,
    dry_run: bool,
    confirm: Confirm,
) -> io::Result<()> {
    run_with(
        home,
        operation,
        dry_run,
        |args| Command::new("/bin/launchctl").args(args).output(),
        thread::sleep,
        confirm,
    )
}

/// Polls of `launchctl print` after `bootout`, `RELOAD_PAUSE` apart: about 10 s.
const BOOTOUT_POLLS: usize = 100;
const BOOTSTRAP_ATTEMPTS: usize = 5;
const RELOAD_PAUSE: Duration = Duration::from_millis(100);

fn run_with(
    home: &Path,
    operation: &Operation,
    dry_run: bool,
    launch: impl Fn(&[&OsStr]) -> io::Result<Output>,
    pause: impl Fn(Duration),
    confirm: Confirm,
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

    let old_log = installed_log(&plist);
    if let &Operation::Install { ref log, purge } = operation {
        fs::create_dir_all(&agents)?;
        // launchd would create a missing log directory with mode 0744.
        let directory = log.parent().expect("an absolute log path has a directory");
        fs::create_dir_all(directory).map_err(|error| {
            io::Error::other(format!("cannot create {}: {error}", directory.display()))
        })?;
        let mut staging = tempfile::NamedTempFile::new_in(&agents)?;
        staging.write_all(agent_plist(log).as_bytes())?;
        staging.persist(&plist)?;
        if !dry_run {
            // `kickstart -k` would restart the definition launchd already holds, not this plist.
            if loaded(&launch, &service)? {
                launchctl(&launch, &[OsStr::new("bootout"), OsStr::new(&service)])?;
                gone(&launch, &service, &pause)?;
            }
            bootstrap(&launch, &domain, &plist, &pause)?;
        }
        if let Some(old) = old_log.filter(|old| old != log) {
            retire_logs(&old, purge, confirm);
        }
    } else if let &Operation::Uninstall { purge } = operation {
        if !dry_run && loaded(&launch, &service)? {
            launchctl(&launch, &[OsStr::new("bootout"), OsStr::new(&service)])?;
        }
        match fs::remove_file(plist) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(old) = old_log {
            retire_logs(&old, purge, confirm);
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

fn gone(
    launch: &impl Fn(&[&OsStr]) -> io::Result<Output>,
    service: &str,
    pause: &impl Fn(Duration),
) -> io::Result<()> {
    for _ in 0..BOOTOUT_POLLS {
        if !loaded(launch, service)? {
            return Ok(());
        }
        pause(RELOAD_PAUSE);
    }
    Err(io::Error::other(
        "the old maq service is still loaded after bootout, so the new plist is not in use; run maq service install again",
    ))
}

// After a bootout nothing is loaded and KeepAlive cannot help, so a failure here must be loud.
fn bootstrap(
    launch: &impl Fn(&[&OsStr]) -> io::Result<Output>,
    domain: &str,
    plist: &Path,
    pause: &impl Fn(Duration),
) -> io::Result<()> {
    let args = [
        OsStr::new("bootstrap"),
        OsStr::new(domain),
        plist.as_os_str(),
    ];
    let mut attempt = 1;
    loop {
        match launchctl(launch, &args) {
            Ok(()) => return Ok(()),
            Err(error) if attempt >= BOOTSTRAP_ATTEMPTS => {
                return Err(io::Error::other(format!(
                    "maq is not loaded: {error}; run maq service install again"
                )));
            }
            Err(_) => {
                attempt += 1;
                pause(RELOAD_PAUSE);
            }
        }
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

    fn install(home: &Path) -> Operation {
        Operation::Install {
            log: home.join("Library/Logs/maq/daemon.log"),
            purge: false,
        }
    }

    fn exit(code: i32) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: vec![],
            stderr: b"launchd said no".to_vec(),
        }
    }

    /// A fake launchd with a loaded service that stays visible for `lingering` prints after
    /// `bootout`, and whose `bootstrap` fails `refusals` times. Returns the result and the calls.
    fn reinstall(lingering: usize, refusals: usize) -> (io::Result<()>, Vec<String>) {
        let home = tempfile::tempdir().expect("test HOME");
        let calls = std::sync::Mutex::new(Vec::new());
        let state = std::sync::Mutex::new((true, lingering, refusals));
        let result = run_with(
            home.path(),
            &install(home.path()),
            false,
            |args| {
                let operation = args[0].to_string_lossy().into_owned();
                calls.lock().expect("calls").push(operation.clone());
                let mut state = state.lock().expect("state");
                let (loaded, lingering, refusals) = &mut *state;
                Ok(exit(match operation.as_str() {
                    "print" if *loaded => 0,
                    "print" if *lingering > 0 => {
                        *lingering -= 1;
                        0
                    }
                    "print" => 113,
                    "bootout" => {
                        *loaded = false;
                        0
                    }
                    "bootstrap" if *refusals > 0 => {
                        *refusals -= 1;
                        5
                    }
                    "bootstrap" => 0,
                    operation => panic!("unexpected operation {operation}"),
                }))
            },
            |_| {},
            &|_| None,
        );
        (result, calls.into_inner().expect("calls"))
    }

    #[test]
    fn install_on_a_loaded_service_reloads_the_new_plist() {
        let (result, calls) = reinstall(2, 1);
        result.expect("install");
        assert_eq!(
            calls,
            [
                "print",
                "bootout",
                "print",
                "print",
                "print",
                "bootstrap",
                "bootstrap"
            ]
        );
    }

    #[test]
    fn install_fails_loudly_when_launchd_will_not_load_the_service_again() {
        let (result, calls) = reinstall(0, usize::MAX);
        let message = result.expect_err("bootstrap never succeeds").to_string();
        assert!(message.contains("maq is not loaded"), "{message}");
        assert!(message.contains("launchd said no"), "{message}");
        assert!(calls.iter().filter(|call| *call == "bootstrap").count() > 1);
    }

    #[test]
    fn install_gives_up_when_the_old_service_never_leaves() {
        let (result, calls) = reinstall(usize::MAX, 0);
        let message = result.expect_err("bootout never completes").to_string();
        assert!(!message.contains("is not loaded"), "{message}");
        assert!(message.contains("still loaded"), "{message}");
        assert!(!calls.contains(&String::from("bootstrap")));
    }

    #[test]
    fn uninstall_waits_for_an_install_before_removing_its_plist() {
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
                run_with(
                    home,
                    &install(home),
                    false,
                    |args| match args[0].to_str() {
                        Some("print") => Ok(exit(113)),
                        Some("bootstrap") => {
                            bootstrapping.send(()).expect("started bootstrap notice");
                            finish_bootstrap.recv().expect("allow bootstrap");
                            loaded.store(true, Ordering::SeqCst);
                            Ok(exit(0))
                        }
                        operation => panic!("unexpected install operation {operation:?}"),
                    },
                    |_| {},
                    &|_| None,
                )
            });
            bootstrap_started
                .recv_timeout(Duration::from_secs(3))
                .expect("install reached launchctl");
            let uninstall = scope.spawn(move || {
                uninstalling.send(()).expect("starting uninstall");
                run_with(
                    home,
                    &Operation::Uninstall { purge: false },
                    false,
                    |args| match args[0].to_str() {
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
                    },
                    |_| {},
                    &|_| None,
                )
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

    /// Runs an operation against a launchd that loads and unloads at once.
    fn quick(home: &Path, operation: &Operation, answer: Option<bool>) -> Vec<PathBuf> {
        let asked = std::sync::Mutex::new(Vec::new());
        let loaded = AtomicBool::new(false);
        run_with(
            home,
            operation,
            false,
            |args| {
                let code = match args[0].to_str() {
                    Some("print") => {
                        if loaded.load(Ordering::SeqCst) {
                            0
                        } else {
                            113
                        }
                    }
                    Some("bootstrap") => {
                        loaded.store(true, Ordering::SeqCst);
                        0
                    }
                    Some("bootout") => {
                        loaded.store(false, Ordering::SeqCst);
                        0
                    }
                    operation => panic!("unexpected operation {operation:?}"),
                };
                Ok(exit(code))
            },
            |_| {},
            &|log| {
                asked.lock().expect("asked").push(log.to_path_buf());
                answer
            },
        )
        .expect("service operation");
        asked.into_inner().expect("asked")
    }

    fn write_logs(log: &Path) {
        fs::create_dir_all(log.parent().expect("log directory")).expect("log directory");
        for file in log_files(log) {
            fs::write(file, "a line\n").expect("log");
        }
    }

    #[test]
    fn the_plist_names_the_log_for_launchd_and_for_the_daemon() {
        let home = tempfile::tempdir().expect("test HOME");
        let log = home.path().join("logs & more/maq.log");
        quick(
            home.path(),
            &Operation::Install {
                log: log.clone(),
                purge: false,
            },
            None,
        );
        let plist = home.path().join("Library/LaunchAgents/maq.plist");
        let text = fs::read_to_string(&plist).expect("plist");
        let escaped = escape(&log.to_string_lossy());
        assert!(
            text.contains(&format!(
                "<string>--log</string>\n        <string>{escaped}</string>"
            )),
            "{text}"
        );
        assert_eq!(
            text.matches(&format!("<string>{escaped}</string>")).count(),
            3,
            "{text}"
        );
        assert_eq!(installed_log(&plist), Some(log.clone()));
        assert!(log.parent().expect("log directory").is_dir());
    }

    #[test]
    fn a_new_log_path_asks_before_deleting_the_old_log() {
        for (answer, purge, kept) in [
            (None, false, true),
            (Some(false), false, true),
            (Some(true), false, false),
            (None, true, false),
        ] {
            let home = tempfile::tempdir().expect("test HOME");
            let old = home.path().join("old/daemon.log");
            quick(
                home.path(),
                &Operation::Install {
                    log: old.clone(),
                    purge: false,
                },
                None,
            );
            write_logs(&old);
            let new = home.path().join("new/daemon.log");
            let asked = quick(home.path(), &Operation::Install { log: new, purge }, answer);
            assert_eq!(asked, if purge { vec![] } else { vec![old.clone()] });
            for file in log_files(&old) {
                assert_eq!(
                    file.exists(),
                    kept,
                    "{answer:?} {purge}: {}",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn reinstalling_on_the_same_path_never_asks() {
        let home = tempfile::tempdir().expect("test HOME");
        quick(home.path(), &install(home.path()), None);
        write_logs(&home.path().join("Library/Logs/maq/daemon.log"));
        assert_eq!(
            quick(home.path(), &install(home.path()), Some(true)),
            Vec::<PathBuf>::new()
        );
        assert!(home.path().join("Library/Logs/maq/daemon.log").exists());
    }

    #[test]
    fn uninstall_asks_before_deleting_the_log() {
        for (answer, purge, kept) in [
            (None, false, true),
            (Some(true), false, false),
            (None, true, false),
        ] {
            let home = tempfile::tempdir().expect("test HOME");
            let log = home.path().join("Library/Logs/maq/daemon.log");
            quick(home.path(), &install(home.path()), None);
            write_logs(&log);
            quick(home.path(), &Operation::Uninstall { purge }, answer);
            for file in log_files(&log) {
                assert_eq!(
                    file.exists(),
                    kept,
                    "{answer:?} {purge}: {}",
                    file.display()
                );
            }
        }
    }
}
