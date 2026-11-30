use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

const MAQ: &str = env!("CARGO_BIN_EXE_maq");
static PATH_ID: AtomicU64 = AtomicU64::new(0);

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

struct Job {
    child: Option<Child>,
    stderr: std::sync::mpsc::Receiver<String>,
}

impl Job {
    fn start(cmd: &mut Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn maq run");
        let stderr: ChildStderr = child.stderr.take().expect("stderr pipe");
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            stderr: recv,
        }
    }

    fn line(&self) -> String {
        self.stderr
            .recv_timeout(Duration::from_secs(3))
            .expect("maq stderr line")
    }

    fn signal(&self, signal: &str) {
        let pid = self.child.as_ref().expect("running job").id();
        assert!(
            Command::new("/bin/kill")
                .args([signal, &pid.to_string()])
                .status()
                .expect("signal maq run")
                .success()
        );
    }

    fn release(&mut self) {
        self.child
            .as_mut()
            .expect("running job")
            .stdin
            .take()
            .expect("stdin pipe")
            .write_all(b"release\n")
            .expect("release command");
    }

    fn finish(mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(3);
        let child = self.child.as_mut().expect("running job");
        while child.try_wait().expect("poll maq run").is_none() {
            assert!(Instant::now() < deadline, "maq run did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        self.child
            .take()
            .expect("finished job")
            .wait_with_output()
            .expect("collect maq run")
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            child.stdin.take();
            let pid = child.id().to_string();
            // Give maq a chance to forward TERM before killing the wrapper on test failure.
            let _ = Command::new("/bin/kill").args(["-TERM", &pid]).output();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn budget_request() -> String {
    let out = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .expect("read physical RAM");
    assert!(out.status.success());
    let ram: u64 = String::from_utf8(out.stdout)
        .expect("RAM as UTF-8")
        .trim()
        .parse()
        .expect("RAM in bytes");
    // The default profile, balanced, sets the budget to 75 % of physical RAM.
    format!("{}M", ram / (1024 * 1024) * 3 / 4)
}

fn hold_budget(daemon: &Daemon) -> Job {
    hold_request(daemon, &budget_request())
}

fn hold_request(daemon: &Daemon, request: &str) -> Job {
    let job = Job::start(daemon.maq().args([
        "run",
        "--mem",
        request,
        "--",
        "/bin/sh",
        "-c",
        "printf 'holder ready\\n' >&2; read -r release",
    ]));
    assert_eq!(job.line(), "maq: granted");
    assert_eq!(job.line(), "holder ready");
    job
}

#[test]
fn status_reports_measured_footprint_and_cpu_for_a_live_job() {
    let daemon = Daemon::start();
    let mut job = Job::start(daemon.maq().args([
        "run",
        "--mem",
        "1G",
        "--",
        "/usr/bin/perl",
        "-MTime::HiRes=clock_gettime,CLOCK_PROCESS_CPUTIME_ID",
        "-e",
        "my $worker = fork(); die 'fork failed' unless defined $worker; \
        if ($worker) { print STDERR qq(worker $worker\n); scalar <STDIN>; waitpid($worker, 0); exit 0 } \
        my $start = clock_gettime(CLOCK_PROCESS_CPUTIME_ID); \
        1 while clock_gettime(CLOCK_PROCESS_CPUTIME_ID) - $start < 0.25; \
        exit 0;",
    ]));
    assert_eq!(job.line(), "maq: granted");
    let worker = job.line();
    let worker = worker.strip_prefix("worker ").expect("measured worker pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = Command::new("/bin/ps")
            .args(["-p", worker, "-o", "state="])
            .output()
            .expect("worker process state");
        if String::from_utf8_lossy(&status.stdout)
            .trim_start()
            .starts_with('Z')
        {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not exit");
        std::thread::sleep(Duration::from_millis(25));
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let out = daemon
            .maq()
            .args(["status", "--json"])
            .output()
            .expect("status JSON");
        assert!(out.status.success());
        let jobs: Value = serde_json::from_slice(&out.stdout).expect("status JSON");
        if jobs[0]["cpu_seconds"]
            .as_f64()
            .is_some_and(|seconds| (0.24..1.0).contains(&seconds))
        {
            assert!(jobs[0]["footprint"].as_u64().is_some_and(|bytes| bytes > 0));
            assert_eq!(jobs[0]["reservation"], 1_073_741_824);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "live job should report the quarter-second spent on CPU: {jobs}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = daemon.maq().arg("status").output().expect("text status");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("text status as UTF-8");
    let footprint = text.lines().nth(1).and_then(|line| line.split('\t').nth(4));
    assert!(
        matches!(footprint, Some(value) if value != "-" && value != "0G"),
        "{text}"
    );

    job.release();
    assert!(job.finish().status.success());
}

/// `maq: 2026-11-30T10:00:00.250Z <text>`: the wall-clock stamp a file log needs (#18).
fn stamped(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("maq: ")?;
    let (stamp, text) = rest.split_once(' ')?;
    let shape = stamp.len() == 24
        && stamp.ends_with('Z')
        && stamp.as_bytes()[10] == b'T'
        && stamp.as_bytes()[19] == b'.';
    shape.then_some(text)
}

#[test]
fn daemon_logs_a_timestamped_cliff_snapshot_at_start() {
    let mut daemon = Daemon::start_with(Command::new(MAQ).arg("daemon").stderr(Stdio::piped()));
    let stderr = daemon.child.stderr.take().expect("daemon stderr pipe");
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains(" cliff counters=") && send.send(line).is_err() {
                break;
            }
        }
    });
    let line = recv
        .recv_timeout(Duration::from_secs(3))
        .expect("cliff snapshot");
    let text = stamped(&line).unwrap_or_else(|| panic!("no timestamp: {line}"));
    assert!(text.starts_with("cliff counters="), "{line}");
    assert!(text.contains("delta=none"), "{line}");
    for field in [
        "segments",
        "segment_limit",
        "compressed_pages",
        "compressed_page_limit",
        "swap_total_bytes",
        "swap_used_bytes",
        "swap_free_bytes",
        "vm_disk_free_bytes",
    ] {
        assert!(line.contains(&format!("{field}: ")), "{line}");
    }
}

#[test]
fn daemon_serves_status_when_no_one_drains_its_tick_log() {
    let (mut sink, _reader) = UnixStream::pair().expect("log socket pair");
    sink.set_nonblocking(true).expect("fill log socket");
    loop {
        match sink.write(&[b'x'; 4096]) {
            Ok(0) => panic!("log socket made no progress"),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("could not fill log socket: {error}"),
        }
    }
    while matches!(sink.write(b"x"), Ok(1)) {}
    sink.set_nonblocking(false).expect("blocking stderr");

    let daemon = Daemon::start_with(Command::new(MAQ).arg("daemon").stderr(OwnedFd::from(sink)));
    let job = Job::start(
        daemon
            .maq()
            .args(["run", "--mem", "1G", "--", "/usr/bin/true"]),
    );
    // The gate starts unmeasured, so a grant proves a tick completed with the sink blocked.
    let first = job.line();
    if first == "maq: waiting for the pressure gate" {
        assert_eq!(job.line(), "maq: granted");
    } else {
        assert_eq!(first, "maq: granted");
    }
    assert!(job.finish().status.success());
    let mut status = daemon
        .maq()
        .args(["status", "--json"])
        .stdout(Stdio::null())
        .spawn()
        .expect("status process");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(code) = status.try_wait().expect("poll status") {
            assert!(code.success());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = status.kill();
    let _ = status.wait();
    panic!("the daemon stopped serving status with a blocked log reader");
}

#[test]
fn run_reports_a_short_commands_peak_only_when_it_exceeds_the_request() {
    let daemon = Daemon::start();
    for (request, exceeds) in [("1M", true), ("1G", false)] {
        let job = Job::start(daemon.maq().args([
            "run", "--mem", request, "--", "/usr/bin/perl", "-e",
            "my $buffer = 'q' x (24 * 1024 * 1024); syswrite(STDOUT, substr($buffer, -1)); exit 42;",
        ]));
        assert_eq!(job.line(), "maq: granted");
        let peak = job.stderr.recv_timeout(Duration::from_secs(3)).ok();
        assert_eq!(job.finish().status.code(), Some(42));
        if exceeds {
            let peak = peak.expect("peak diagnostic for a short command");
            assert!(
                peak.starts_with("maq: peak ") && peak.ends_with(" > request 1M"),
                "{peak}"
            );
        } else {
            assert_eq!(peak, None);
        }
    }
}

#[test]
fn reports_default_request_and_releases_budget_on_done() {
    let daemon = Daemon::start_configured("budget = \"4G\"\nrestart_wait = \"0s\"");
    let mut first = hold_request(&daemon, "4G");
    let second = Job::start(daemon.maq().args(["run", "--", "/bin/echo", "admitted"]));
    assert_eq!(second.line(), "maq: no --mem specified, requesting 4G");
    assert_eq!(
        second.line(),
        "maq: waiting for memory: need 4G, 0G free in budget"
    );
    assert!(second.stderr.try_recv().is_err());
    let json = daemon
        .maq()
        .args(["status", "--json"])
        .output()
        .expect("status");
    assert!(json.status.success());
    let jobs: Vec<Value> = serde_json::from_slice(&json.stdout).expect("JSON status");
    assert_eq!(jobs.len(), 2);
    let running = &jobs[0];
    let waiting = &jobs[1];
    assert_eq!(running["state"], "running");
    assert_eq!(running["reservation"], running["request"]);
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["request"], 4 * 1024 * 1024 * 1024u64);
    assert_eq!(waiting["reservation"], 0);
    assert_eq!(waiting["attempt"], 1);
    assert!(waiting["wait_time"].as_u64().is_some());
    assert_ne!(waiting["id"], running["id"]);
    assert!(
        waiting["cwd"]
            .as_str()
            .is_some_and(|cwd| cwd.starts_with('/'))
    );
    assert_eq!(
        waiting["command"],
        serde_json::json!(["/bin/echo", "admitted"])
    );
    let plain = daemon.maq().arg("status").output().expect("human status");
    let plain = String::from_utf8(plain.stdout).expect("text status");
    assert!(
        plain.contains(
            "ID\tSTATE\tREQUEST\tRESERVATION\tFOOTPRINT\tWAIT (MS)\tATTEMPT\tCWD\tCOMMAND"
        )
    );
    assert!(plain.contains("waiting\t4G\t0G"));
    first.release();
    assert!(first.finish().status.success());
    assert_eq!(second.line(), "maq: granted");
    assert_eq!(second.finish().stdout, b"admitted\n");
}

#[test]
fn cancels_each_waiting_signal_without_starting_the_command() {
    let daemon = Daemon::start();
    let mut first = hold_budget(&daemon);
    for (signal, exit) in [("-INT", 130), ("-TERM", 143), ("-HUP", 129)] {
        let job = Job::start(daemon.maq().args([
            "run",
            "--mem",
            "1G",
            "--",
            "/bin/echo",
            "must not run",
        ]));
        assert!(job.line().starts_with("maq: waiting for memory:"));
        job.signal(signal);
        let out = job.finish();
        assert_eq!(out.status.code(), Some(exit));
        assert_eq!(out.stdout, [0u8; 0]);
    }
    let status = daemon
        .maq()
        .args(["status", "--json"])
        .output()
        .expect("status after cancel");
    let jobs: Vec<Value> = serde_json::from_slice(&status.stdout).expect("JSON status");
    assert_eq!(jobs.len(), 1);
    first.release();
    assert!(first.finish().status.success());
}

#[test]
fn a_signal_thaws_the_frozen_group_after_the_daemon_marks_it_exiting() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("brake.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake peer");
    let job = Job::start(daemon.maq().env("MAQ_SOCKET", &path).args([
        "run",
        "--mem",
        "1G",
        "--",
        "/usr/bin/perl",
        "-e",
        "print STDERR qq(ready\n); sleep 30",
    ]));
    let mut wire = grant_brake_test(&listener);
    let started = read_brake_frame(&mut wire);
    assert_eq!(started["type"], "started");
    assert_eq!(started["control"], true);
    let pgid = started["pgid"].as_u64().expect("started pgid").to_string();
    assert_eq!(job.line(), "maq: granted");
    assert_eq!(job.line(), "ready");

    let action = |serial, action| serde_json::json!({"type":"control_group","serial":serial,"action":action});
    let result = |serial, applied| serde_json::json!({"type":"group_controlled","serial":serial,"applied":applied});
    for (serial, command, notice) in [
        (1, "freeze", "frozen"),
        (2, "resume", "resumed"),
        (3, "freeze", "frozen"),
    ] {
        prepare_brake_test(&mut wire, serial);
        send_brake_frame(&mut wire, &action(serial, command));
        assert_eq!(read_brake_frame(&mut wire), result(serial, true));
        assert_eq!(job.line(), format!("maq: {notice}"));
        if serial == 1 {
            send_brake_frame(
                &mut wire,
                &serde_json::json!({"type":"frozen_heartbeat","elapsed":60,"position":2}),
            );
            assert_eq!(job.line(), "maq: still frozen: 60s elapsed, position 2");
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let out = Command::new("/bin/ps")
                .args(["-o", "state=", "-p", &pgid])
                .output()
                .expect("probe command state");
            assert!(out.status.success(), "the command remains alive");
            let state = String::from_utf8_lossy(&out.stdout);
            if state.trim().starts_with('T') == (command == "freeze") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "command never reached {notice} state after action {serial}: {state}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    job.signal("-TERM");
    assert_eq!(read_brake_frame(&mut wire)["type"], "exiting");
    send_brake_frame(&mut wire, &action(4, "freeze"));
    assert_eq!(read_brake_frame(&mut wire), result(4, false));
    send_brake_frame(&mut wire, &serde_json::json!({"type":"exit_acknowledged"}));
    assert_eq!(read_brake_frame(&mut wire)["type"], "exit_thawed");
    assert_eq!(job.line(), "maq: resumed");
    let done = read_brake_frame(&mut wire);
    assert_eq!(done["type"], "done");
    assert_eq!(done["exit"], 143);
    send_brake_frame(&mut wire, &serde_json::json!({"type":"finished","peak":0}));
    assert_eq!(job.finish().status.code(), Some(143));
    fs::remove_file(path).expect("remove fake listener path");
}

#[test]
fn cliff_kill_waits_for_the_group_and_requeues_once_at_the_head() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("cliff.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake peer");
    let job = Job::start(daemon.maq().env("MAQ_SOCKET", &path).args([
        "run",
        "--mem",
        "1G",
        "--",
        "/usr/bin/perl",
        "-e",
        "defined(my $child = fork()) or die; if ($child) { print STDERR qq($child\n); } sleep 30",
    ]));
    let mut original_request: Option<Value> = None;
    let mut descendant: Option<String> = None;
    let mut wire = connect_fake_peer(&listener);
    for attempt in 1_u32..=2 {
        let request = read_brake_frame(&mut wire);
        if let Some(pid) = descendant.take() {
            assert_descendant_exited(&pid);
        }
        assert_eq!(request["type"], "request");
        assert_eq!(request["mem"], 1_u64 << 30);
        assert_eq!(request["attempt"], attempt);
        assert_eq!(request["at_head"], attempt == 2);
        assert_eq!(request["previous_peak"].is_u64(), attempt == 2);
        if let Some(original) = &original_request {
            for key in ["enqueued_at", "cwd", "argv", "mem"] {
                assert_eq!(
                    &request[key],
                    original.get(key).expect("original request field")
                );
            }
        } else {
            original_request = Some(request);
        }
        send_brake_frame(
            &mut wire,
            &serde_json::json!({"type":"accepted","mem":1_u64 << 30}),
        );
        if attempt == 2 {
            assert_eq!(job.line(), "maq: requeued at the head");
        }
        send_brake_frame(
            &mut wire,
            &serde_json::json!({"type":"grant","id":attempt,"nice":0}),
        );
        let started = read_brake_frame(&mut wire);
        assert_eq!(started["type"], "started");
        assert_eq!(job.line(), "maq: granted");
        let pid = job.line();
        assert!(pid.parse::<u32>().is_ok(), "descendant PID: {pid}");
        let serial = u64::from(attempt);
        prepare_brake_test(&mut wire, serial);
        send_brake_frame(
            &mut wire,
            &serde_json::json!({
                "type":"cliff_kill","serial":serial,"attempt":attempt,"max_attempts":2
            }),
        );
        assert_eq!(
            read_brake_frame(&mut wire),
            serde_json::json!({"type":"group_controlled","serial":serial,"applied":true})
        );
        assert_eq!(job.line(), "maq: killed at the cliff");
        if attempt == 1 {
            descendant = Some(pid);
        } else {
            let done = read_brake_frame(&mut wire);
            assert_eq!(done["type"], "done");
            assert_eq!(done["exit"], 137);
            assert_descendant_exited(&pid);
            send_brake_frame(&mut wire, &serde_json::json!({"type":"finished","peak":0}));
        }
    }
    assert_eq!(job.line(), "maq: killed at the cliff 2 times, not retrying");
    assert_eq!(job.finish().status.code(), Some(137));
    fs::remove_file(path).expect("remove fake listener path");
}

fn assert_descendant_exited(pid: &str) {
    let process = Command::new("/bin/ps")
        .args(["-o", "state=", "-p", pid])
        .output()
        .expect("descendant status");
    assert!(
        !process.status.success() || process.stdout.starts_with(b"Z"),
        "descendant still live at attempt completion: {:?}",
        process.stdout
    );
}

fn read_brake_frame(wire: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    wire.read_line(&mut line).expect("client frame");
    serde_json::from_str(&line).expect("client JSON")
}

fn send_brake_frame(wire: &mut BufReader<UnixStream>, frame: &Value) {
    writeln!(wire.get_mut(), "{frame}").expect("daemon frame");
}

fn prepare_brake_test(wire: &mut BufReader<UnixStream>, serial: u64) {
    send_brake_frame(
        wire,
        &serde_json::json!({"type":"prepare_group","serial":serial}),
    );
    assert_eq!(
        read_brake_frame(wire),
        serde_json::json!({"type":"group_ready","serial":serial})
    );
}

fn connect_fake_peer(listener: &std::os::unix::net::UnixListener) -> BufReader<UnixStream> {
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let deadline = Instant::now() + Duration::from_secs(3);
    let wire = loop {
        match listener.accept() {
            Ok((wire, _)) => break wire,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client did not connect");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("client connection: {error}"),
        }
    };
    wire.set_nonblocking(false).expect("blocking wire");
    wire.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("wire timeout");
    let mut wire = BufReader::new(wire);
    let hello = read_brake_frame(&mut wire);
    assert_eq!(hello["type"], "hello");
    send_brake_frame(
        &mut wire,
        &serde_json::json!({"type":"welcome","v":hello["v"]}),
    );
    wire
}

fn grant_brake_test(listener: &std::os::unix::net::UnixListener) -> BufReader<UnixStream> {
    let mut wire = connect_fake_peer(listener);
    assert_eq!(read_brake_frame(&mut wire)["type"], "request");
    send_brake_frame(
        &mut wire,
        &serde_json::json!({"type":"grant","id":7,"nice":0}),
    );
    wire
}

#[test]
fn forwards_signals_to_group_and_escalates_a_second_signal_to_maq() {
    let daemon = Daemon::start();
    let job = Job::start(daemon.maq().args([
        "run",
        "--mem",
        "1G",
        "--",
        "/usr/bin/perl",
        "-e",
        r#"
        $SIG{INT} = sub {};
        defined(my $child = fork()) or die "fork: $!";
        if (!$child) {
            $SIG{INT} = sub { print STDERR "received\n"; $SIG{INT} = 'IGNORE' };
            print STDERR "ready\n";
            sleep 1 while 1;
        }
        sleep 1 while 1;
    "#,
    ]));
    assert_eq!(job.line(), "maq: granted");
    assert_eq!(job.line(), "ready");
    job.signal("-INT");
    assert_eq!(job.line(), "received");
    job.signal("-INT");
    assert_eq!(job.finish().status.code(), Some(137));

    for (signal, exit) in [("-INT", 130), ("-TERM", 143), ("-HUP", 129)] {
        let job = Job::start(daemon.maq().args([
            "run",
            "--mem",
            "1G",
            "--",
            "/bin/sh",
            "-c",
            "echo ready >&2; exec /bin/sleep 30",
        ]));
        assert_eq!(job.line(), "maq: granted");
        assert_eq!(job.line(), "ready");
        job.signal(signal);
        assert_eq!(job.finish().status.code(), Some(exit));
    }
}

#[test]
fn preserves_cwd_env_streams_group_and_direct_bypass() {
    let daemon = Daemon::start();
    let output = daemon
        .maq()
        .current_dir(&daemon.dir)
        .env("MARKER", "synthetic")
        .env("MAQ_BIN", MAQ)
        .args([
            "run",
            "--mem",
            "1G",
            "--",
            "/bin/sh",
            "-c",
            r#"
        [ "$$" = "$(/bin/ps -o pgid= -p $$ | /usr/bin/tr -d ' ')" ] || exit 41
        [ -n "$MAQ_JOB" ] || exit 42
        echo "$MARKER"
        echo "$PWD"
        echo child-stderr >&2
        MAQ_SOCKET=/nonexistent/maq.sock "$MAQ_BIN" run --mem 1G -- /bin/echo nested
        "#,
        ])
        .output()
        .expect("run command with caller environment");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("command stdout");
    assert_eq!(
        stdout,
        format!(
            "synthetic\n{}\nnested\n",
            daemon.dir.canonicalize().expect("physical cwd").display()
        )
    );
    assert_eq!(output.stderr, b"maq: granted\nchild-stderr\n");
    let output = daemon
        .maq()
        .env("CI", "true")
        .env("MAQ_SOCKET", "/nonexistent/maq.sock")
        .args(["run", "--mem", "1G", "--", "/bin/echo", "CI bypass"])
        .output()
        .expect("CI command");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"CI bypass\n");
    assert_eq!(output.stderr, [0u8; 0]);

    let output = daemon
        .maq()
        .args(["run", "--mem", "1G", "--", &daemon.dir.to_string_lossy()])
        .output()
        .expect("nonexecutable command");
    assert_eq!(output.status.code(), Some(126));
    let output = daemon
        .maq()
        .args(["run", "--mem", "1G", "--", "/nonexistent/maq-command"])
        .output()
        .expect("missing command");
    assert_eq!(output.status.code(), Some(127));
}

#[test]
fn rejects_a_protocol_version_on_both_ends_before_a_command_can_run() {
    let daemon = Daemon::start();
    let mut wire = UnixStream::connect(&daemon.socket).expect("connect to daemon");
    wire.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("read timeout");
    wire.write_all(b"{\"type\":\"hello\",\"v\":999}\n")
        .expect("send wrong version");
    let response: Value = serde_json::from_reader(wire).expect("version refusal");
    assert_eq!(response["type"], "refused");

    let socket = daemon.dir.join("fake.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind fake daemon");
    let fake = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("client connection");
        let mut hello = String::new();
        BufReader::new(&socket)
            .read_line(&mut hello)
            .expect("client hello");
        socket
            .write_all(b"{\"type\":\"welcome\",\"v\":999}\n")
            .expect("reply with wrong version");
    });
    let output = daemon
        .maq()
        .env("MAQ_SOCKET", &socket)
        .args(["run", "--mem", "1G", "--", "/bin/echo", "must not run"])
        .output()
        .expect("run against fake version");
    fake.join().expect("fake daemon");
    fs::remove_file(socket).expect("remove fake socket");
    assert_eq!(output.status.code(), Some(125));
    assert_eq!(output.stdout, [0u8; 0]);
    assert_eq!(
        output.stderr,
        b"maq: protocol version refused, run maq service install\n"
    );
}

#[test]
fn foreground_job_reads_the_callers_tty() {
    let daemon = Daemon::start();
    let mut script = Command::new("/usr/bin/script");
    script.env("MAQ_SOCKET", &daemon.socket).env_remove("MAQ_JOB").env_remove("CI")
        .args(["-q", "/dev/null", MAQ, "run", "--mem", "1G", "--", "/bin/sh", "-c",
            r#"test -t 0 && test -t 1 && test -t 2 && read -r value && printf 'tty read %s\n' "$value""#]);
    let mut job = Job::start(&mut script);
    job.child
        .as_mut()
        .expect("script process")
        .stdin
        .as_mut()
        .expect("script input")
        .write_all(b"release\n")
        .expect("write terminal input");
    let output = job.finish();
    assert!(output.status.success(), "{output:?}");
    let transcript = String::from_utf8(output.stdout).expect("terminal transcript");
    assert!(transcript.contains("tty read release"), "{transcript:?}");
}

#[test]
fn brake_notices_do_not_stop_the_background_client_on_a_tostop_terminal() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("brake-tty.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake peer");
    // Keep a parent in the controlling session while maq has its own process
    // group. Darwin rejects TOSTOP writes from orphaned groups with EIO.
    let supervisor = r"
import os, signal, subprocess, sys, termios
attrs = termios.tcgetattr(0)
attrs[3] |= termios.TOSTOP
termios.tcsetattr(0, termios.TCSANOW, attrs)
def foreground():
    os.setpgid(0, 0)
    mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTTOU})
    os.tcsetpgrp(0, os.getpgrp())
    signal.pthread_sigmask(signal.SIG_SETMASK, mask)
client = subprocess.Popen(sys.argv[1:], preexec_fn=foreground)
try:
    sys.exit(client.wait(timeout=8))
except subprocess.TimeoutExpired:
    client.kill()
    client.wait()
    raise
";
    let mut script = Command::new("/usr/bin/script");
    script
        .env("MAQ_SOCKET", &path)
        .env_remove("MAQ_JOB")
        .env_remove("CI")
        .args([
            "-q",
            "/dev/null",
            "python3",
            "-c",
            supervisor,
            MAQ,
            "run",
            "--mem",
            "1G",
            "--",
            "/bin/sh",
            "-c",
            "echo ready >&2; read -r word",
        ]);
    let mut job = Job::start(&mut script);
    let tty = job
        .child
        .as_mut()
        .expect("script child")
        .stdout
        .take()
        .expect("transcript");
    let (send, transcript) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(tty).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let line = || {
        transcript
            .recv_timeout(Duration::from_secs(2))
            .expect("terminal line")
    };
    let mut wire = grant_brake_test(&listener);
    assert_eq!(read_brake_frame(&mut wire)["type"], "started");
    assert_eq!(line(), "maq: granted");
    assert_eq!(line(), "ready");

    for (serial, action, notice) in [(1, "freeze", "frozen"), (2, "resume", "resumed")] {
        prepare_brake_test(&mut wire, serial);
        send_brake_frame(
            &mut wire,
            &serde_json::json!({"type":"control_group","serial":serial,"action":action}),
        );
        assert_eq!(
            read_brake_frame(&mut wire),
            serde_json::json!({"type":"group_controlled","serial":serial,"applied":true})
        );
        assert_eq!(line(), format!("maq: {notice}"));
    }
    job.child
        .as_mut()
        .expect("script child")
        .stdin
        .as_mut()
        .expect("terminal input")
        .write_all(b"release\n")
        .expect("release command");
    let done = read_brake_frame(&mut wire);
    assert_eq!(
        (done["type"].as_str(), done["exit"].as_i64()),
        (Some("done"), Some(0))
    );
    send_brake_frame(&mut wire, &serde_json::json!({"type":"finished","peak":0}));
    assert!(job.finish().status.success());
    fs::remove_file(path).expect("remove fake listener path");
}

#[test]
fn status_lists_a_queue_larger_than_one_protocol_frame() {
    let daemon = Daemon::start();
    let mut first = hold_budget(&daemon);
    let payload = "x".repeat(1024 * 1024);
    let mut clients = Vec::new();
    for _ in 0..3 {
        let mut client =
            BufReader::new(UnixStream::connect(&daemon.socket).expect("job connection"));
        client
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("wire timeout");
        client
            .get_mut()
            .write_all(b"{\"type\":\"hello\",\"v\":2}\n")
            .expect("client hello");
        let mut line = String::new();
        client.read_line(&mut line).expect("welcome");
        let request = serde_json::json!({
            "type":"request", "mem":1, "cwd":"/", "argv":["/usr/bin/true", &payload],
            "enqueued_at": 1_795_860_000_000_u64, "at_head":false, "attempt":1
        });
        serde_json::to_writer(client.get_mut(), &request).expect("write large request");
        client.get_mut().write_all(b"\n").expect("finish request");
        line.clear();
        client.read_line(&mut line).expect("accepted");
        assert!(line.contains("\"accepted\""));
        clients.push(client);
    }
    let output = daemon
        .maq()
        .args(["status", "--json"])
        .output()
        .expect("collect queue status");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jobs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("JSON status");
    assert_eq!(jobs.len(), 4);
    assert!(jobs[1..].iter().all(|job| job["command"][1] == payload));
    drop(clients);
    first.release();
    assert!(first.finish().status.success());
}

#[test]
fn status_keeps_a_granted_but_unstarted_job_waiting_and_reserved() {
    let daemon = Daemon::start();
    let mut wire = BufReader::new(UnixStream::connect(&daemon.socket).expect("job connection"));
    wire.get_ref()
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("wire timeout");
    wire.get_mut()
        .write_all(
            concat!(
                "{\"type\":\"hello\",\"v\":2}\n",
                "{\"type\":\"request\",\"mem\":1,\"enqueued_at\":0,\"cwd\":\"/\",",
                "\"argv\":[\"/usr/bin/true\"],\"attempt\":1,\"at_head\":false}\n",
            )
            .as_bytes(),
        )
        .expect("request without starting");
    for expected in ["welcome", "accepted", "grant"] {
        let mut line = String::new();
        wire.read_line(&mut line).expect("read daemon response");
        let message: Value = serde_json::from_str(&line).expect("daemon frame");
        assert_eq!(message["type"], expected);
    }
    let output = daemon
        .maq()
        .args(["status", "--json"])
        .output()
        .expect("status");
    let jobs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("JSON status");
    let pending = jobs.first().expect("granted job");
    assert_eq!(pending["reservation"], 1);
    assert_eq!(pending["state"], "waiting");
}

#[test]
fn unsupported_mach_o_is_a_command_that_cannot_execute() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("unsupported");
    let header = [0xfeed_facf_u32, 0x0100_002a, 0, 2, 0, 0, 0, 0];
    fs::write(
        &path,
        header
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )
    .expect("write synthetic Mach-O");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("executable mode");
    let output = daemon
        .maq()
        .args(["run", "--mem", "1G", "--"])
        .arg(&path)
        .output()
        .expect("run unsupported executable");
    fs::remove_file(&path).expect("remove synthetic executable");
    assert_eq!(output.status.code(), Some(126), "{output:?}");
}

#[test]
fn an_open_session_survives_an_exhausted_daemon_descriptor_table() {
    let mut limited = Command::new("/bin/sh");
    limited.args(["-c", "ulimit -n 32; exec \"$1\" daemon", "maq-test", MAQ]);
    let daemon = Daemon::start_with(&mut limited);
    let open_session = || {
        let mut wire =
            BufReader::new(UnixStream::connect(&daemon.socket).expect("client connection"));
        wire.get_ref()
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("wire read timeout");
        wire.get_mut()
            .write_all(b"{\"type\":\"hello\",\"v\":2}\n")
            .expect("client hello");
        wire
    };
    let mut control = open_session();
    let mut line = String::new();
    control
        .read_line(&mut line)
        .expect("existing session welcomed");
    assert!(line.contains("\"welcome\""));
    let mut sessions = Vec::new();
    for _ in 0..32 {
        let mut wire = open_session();
        line.clear();
        if !matches!(wire.read_line(&mut line), Ok(n) if n > 0) {
            break;
        }
        sessions.push(wire);
    }
    assert!(
        !sessions.is_empty() && sessions.len() < 32,
        "test must reach the daemon's FD limit"
    );
    control
        .get_mut()
        .write_all(b"{\"type\":\"status\"}\n")
        .expect("ask existing session for status");
    line.clear();
    control
        .read_line(&mut line)
        .expect("status from existing session");
    assert!(line.contains("\"status_end\""), "{line:?}");
}

#[test]
fn cancels_while_the_daemon_is_still_receiving_the_request() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("slow.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind slow peer");
    let payload = "x".repeat(16 * 1024);
    let job = Job::start(
        daemon
            .maq()
            .env("MAQ_SOCKET", &path)
            .args(["run", "--mem", "1G", "--", "/bin/echo"])
            .args(std::iter::repeat_n(&payload, 14)),
    );
    let (wire, _) = listener.accept().expect("client connection");
    fs::remove_file(path).expect("remove temporary listener path");
    wire.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("wire timeout");
    let mut wire = BufReader::new(wire);
    let mut hello = String::new();
    wire.read_line(&mut hello).expect("client hello");
    wire.get_mut()
        .write_all(b"{\"type\":\"welcome\",\"v\":2}\n")
        .expect("welcome");
    let mut first_byte = [0];
    wire.read_exact(&mut first_byte).expect("start of request");
    assert_eq!(first_byte, *b"{");
    // Hold the peer open without draining the rest of the request.
    job.signal("-TERM");
    let output = job.finish();
    assert_eq!(output.status.code(), Some(143));
    assert_eq!(output.stdout, [0u8; 0]);
    drop(wire);
}

#[test]
fn wire_reports_started_and_done_after_grant_and_cancel_while_waiting() {
    fn read_frame(wire: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        wire.read_line(&mut line).expect("client frame");
        serde_json::from_str(&line).expect("client JSON")
    }

    let daemon = Daemon::start();
    let path = daemon.dir.join("wire.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake peer");
    for grant in [true, false] {
        let job = Job::start(
            daemon
                .maq()
                .env("MAQ_SOCKET", &path)
                .args(["run", "--mem", "1G", "--", "/bin/sh", "-c", "exit 42"]),
        );
        let (wire, _) = listener.accept().expect("client connection");
        wire.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("wire timeout");
        let mut wire = BufReader::new(wire);
        assert_eq!(
            read_frame(&mut wire),
            serde_json::json!({"type":"hello","v":2})
        );
        wire.get_mut()
            .write_all(b"{\"type\":\"welcome\",\"v\":2}\n")
            .expect("welcome");
        let request = read_frame(&mut wire);
        assert_eq!(request["type"], "request");
        assert_eq!(request["mem"], 1_073_741_824);
        if grant {
            wire.get_mut()
                .write_all(b"{\"type\":\"grant\",\"id\":7,\"nice\":0}\n")
                .expect("grant");
            let started = read_frame(&mut wire);
            assert_eq!(started["type"], "started");
            assert!(started["pgid"].as_i64().is_some_and(|pgid| pgid > 1));
            let done = read_frame(&mut wire);
            assert_eq!(done["type"], "done");
            assert_eq!(done["exit"], 42);
            assert!(done["peak"].as_u64().is_some_and(|bytes| bytes > 0));
            wire.get_mut()
                .write_all(b"{\"type\":\"finished\",\"peak\":2147483648}\n")
                .expect("peak reply");
            assert_eq!(job.line(), "maq: granted");
            assert_eq!(job.line(), "maq: peak 2G > request 1G");
            assert_eq!(job.finish().status.code(), Some(42));
        } else {
            wire.get_mut().write_all(b"{\"type\":\"state\",\"state\":\"waiting\",\"reason\":\"head\",\"position\":2,\"need\":1073741824,\"free\":0}\n")
                .expect("waiting state");
            assert_eq!(job.line(), "maq: waiting behind the head");
            job.signal("-HUP");
            assert_eq!(read_frame(&mut wire), serde_json::json!({"type":"cancel"}));
            assert_eq!(job.finish().status.code(), Some(129));
        }
    }
    fs::remove_file(path).expect("remove fake listener path");
}

#[test]
fn status_rejects_a_non_utf8_operand() {
    let daemon = Daemon::start();
    let operand = std::ffi::OsString::from_vec(vec![0xff]);
    let output = daemon
        .maq()
        .arg("status")
        .arg(operand)
        .output()
        .expect("invoke maq");
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Usage: maq status"), "{stderr}");
    assert!(
        stderr.lines().all(|line| line.starts_with("maq:")),
        "{stderr}"
    );
}

impl Daemon {
    fn start() -> Self {
        Self::start_with(Command::new(MAQ).arg("daemon"))
    }

    fn start_configured(config: &str) -> Self {
        Self::start_with_config(Command::new(MAQ).arg("daemon"), config)
    }

    fn start_with(command: &mut Command) -> Self {
        Self::start_with_config(command, "restart_wait = \"0s\"")
    }

    fn start_with_config(command: &mut Command, config: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("test setup or command failed")
            .as_nanos();
        // Darwin's socket path has a 104-byte limit.
        let serial = PATH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/maq-test-{}-{nonce}-{serial}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("test setup or command failed");
        let socket = dir.join("maq.sock");
        let config_dir = dir.join("Library/Application Support/maq");
        fs::create_dir_all(&config_dir).expect("config directory");
        fs::write(config_dir.join("config.toml"), config).expect("write daemon config");
        let child = command
            .env("HOME", &dir)
            .env("MAQ_SOCKET", &socket)
            .stdout(Stdio::null())
            .spawn()
            .expect("test setup or command failed");
        let daemon = Self { child, dir, socket };
        let deadline = Instant::now() + Duration::from_secs(3);
        while UnixStream::connect(&daemon.socket).is_err() {
            assert!(Instant::now() < deadline, "daemon did not bind its socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn spawn(&self) -> Child {
        self.maq()
            .env("HOME", &self.dir)
            .arg("daemon")
            .spawn()
            .expect("spawn daemon")
    }

    fn maq(&self) -> Command {
        let mut command = Command::new(MAQ);
        command
            .env("MAQ_SOCKET", &self.socket)
            .env_remove("MAQ_JOB")
            .env_remove("CI");
        command
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_file(self.socket.with_extension("sock.lock"));
        let config_dir = self.dir.join("Library/Application Support/maq");
        let _ = fs::remove_file(config_dir.join("config.toml"));
        let _ = fs::remove_file(config_dir.join("service.lock"));
        let _ = fs::remove_dir(config_dir);
        let _ = fs::remove_dir(self.dir.join("Library/Application Support"));
        let _ = fs::remove_dir(self.dir.join("Library"));
        let _ = fs::remove_dir(&self.dir);
    }
}

#[test]
fn starts_a_command_through_a_private_socket_and_reports_its_exit() {
    let daemon = Daemon::start_configured("budget = \"6G\"\nrestart_wait = \"0s\"");
    assert_eq!(
        fs::metadata(&daemon.socket)
            .expect("test setup or command failed")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for (command, code) in [
        (&["/usr/bin/true"][..], 0),
        (&["/bin/sh", "-c", "exit 42"][..], 42),
    ] {
        let job = Job::start(
            daemon
                .maq()
                .args(["run", "--mem", "6G", "--"])
                .args(command),
        );
        assert_eq!(job.line(), "maq: granted");
        assert_eq!(job.finish().status.code(), Some(code));
    }
    for invalid in ["6", "6GB", "18446744073709551615G", "+6G", "6\nG"] {
        let output = daemon
            .maq()
            .args(["run", "--mem", invalid, "--", "/usr/bin/true"])
            .output()
            .expect("test setup or command failed");
        assert_eq!(output.status.code(), Some(125), "{invalid:?}");
        let stderr = String::from_utf8(output.stderr).expect("test setup or command failed");
        assert!(!stderr.is_empty() && stderr.lines().all(|line| line.starts_with("maq:")));
    }
}

#[test]
fn an_unknown_or_missing_command_line_profile_fails_before_binding_the_socket() {
    let daemon = Daemon::start();
    for args in [
        &["daemon", "--profile", "turbo"][..],
        &["daemon", "--profile"][..],
    ] {
        let output = daemon
            .maq()
            .env("HOME", &daemon.dir)
            .env("MAQ_SOCKET", daemon.dir.join("other.sock"))
            .args(args)
            .output()
            .expect("daemon should exit");
        assert_eq!(output.status.code(), Some(125), "{args:?}");
        let stderr = String::from_utf8(output.stderr).expect("diagnostic UTF-8");
        assert!(stderr.starts_with("maq: "), "{args:?}: {stderr}");
        assert!(!daemon.dir.join("other.sock").exists(), "{args:?}");
    }
}

#[test]
fn invalid_config_fails_before_binding_the_socket() {
    let daemon = Daemon::start();
    let config_dir = daemon.dir.join("Library/Application Support/maq");
    fs::create_dir_all(&config_dir).expect("config directory");
    let config = config_dir.join("config.toml");
    for invalid in [
        "unknown_key = 1",
        "tick = \"0s\"",
        "budget = \"101%\"",
        "nice = 20",
        "gate_close_ratio = nan",
        "profile = \"turbo\"",
        "freeze_ratio = 1.5",
    ] {
        fs::write(&config, invalid).expect("write invalid config");
        let output = daemon
            .maq()
            .env("HOME", &daemon.dir)
            .env("MAQ_SOCKET", &daemon.socket)
            .arg("daemon")
            .output()
            .expect("invalid config should exit");
        assert_eq!(output.status.code(), Some(125), "{invalid}");
        let stderr = String::from_utf8(output.stderr).expect("diagnostic UTF-8");
        assert!(stderr.contains("config.toml"), "{invalid}: {stderr}");
        assert!(
            stderr.lines().all(|line| stamped(line).is_some()),
            "{stderr}"
        );
    }
    fs::remove_file(config).expect("remove config");
    for directory in [
        config_dir,
        daemon.dir.join("Library/Application Support"),
        daemon.dir.join("Library"),
    ] {
        fs::remove_dir(directory).expect("remove config directory");
    }
}

#[test]
fn service_install_is_idempotent_with_a_live_job_and_uninstall_removes_the_plist() {
    let daemon = Daemon::start();
    let mut job = hold_budget(&daemon);
    let service = |operation| {
        let output = daemon
            .maq()
            .env("HOME", &daemon.dir)
            .env("MAQ_SERVICE_DRY_RUN", "1")
            .args(["service", operation])
            .output()
            .expect("maq service");
        assert!(output.status.success(), "{:?}", output.stderr);
    };
    let agents = daemon.dir.join("Library/LaunchAgents");
    let plist = agents.join("maq.plist");
    service("install");
    let first = fs::read_to_string(&plist).expect("LaunchAgent plist");
    for entry in [
        "<string>maq</string>",
        "<key>RunAtLoad</key>",
        "<key>KeepAlive</key>",
        "<string>/opt/homebrew/bin/maq</string>",
        "<string>daemon</string>",
    ] {
        assert!(first.contains(entry), "{entry} absent: {first}");
    }
    let log = daemon.dir.join("Library/Logs/maq/daemon.log");
    for key in ["StandardErrorPath", "StandardOutPath"] {
        let entry = format!("<key>{key}</key>\n    <string>{}</string>", log.display());
        assert!(first.contains(&entry), "{entry} absent: {first}");
    }
    let daemon_log = format!(
        "<string>--log</string>\n        <string>{}</string>",
        log.display()
    );
    assert!(first.contains(&daemon_log), "{daemon_log} absent: {first}");
    assert!(log.parent().expect("log directory").is_dir());
    service("install");
    assert_eq!(first, fs::read_to_string(&plist).expect("same plist"));
    service("uninstall");
    service("uninstall");
    assert!(!plist.exists());
    assert!(
        log.parent().expect("log directory").is_dir(),
        "uninstall keeps the logs"
    );
    job.release();
    assert!(job.finish().status.success());
    fs::remove_dir(agents).expect("remove test LaunchAgents");
    fs::remove_dir(log.parent().expect("log directory")).expect("remove test log directory");
    fs::remove_dir(daemon.dir.join("Library/Logs")).expect("remove test Logs");
}

fn status_jobs(daemon: &Daemon) -> Value {
    let output = daemon
        .maq()
        .args(["status", "--json"])
        .output()
        .expect("status");
    assert!(output.status.success(), "{:?}", output.stderr);
    serde_json::from_slice(&output.stdout).expect("status JSON")
}

fn eventually(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < deadline, "condition did not hold");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn restarts_after_sigkill_and_restores_reservation_and_order() {
    let mut daemon = Daemon::start_configured("budget = \"2G\"\nrestart_wait = \"2s\"");
    let hold = |name| {
        Job::start(daemon.maq().args([
            "run",
            "--mem",
            "2G",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s started\\n' \"$1\" >&2; read -r release",
            "hold",
            name,
        ]))
    };
    let mut runner = hold("runner");
    while runner.line() != "runner started" {}
    let mut first = hold("first");
    assert!(first.line().starts_with("maq: waiting"));
    let mut second = hold("second");
    assert!(second.line().starts_with("maq: waiting"));

    daemon.child.kill().expect("kill daemon without cleanup");
    daemon.child.wait().expect("reap old daemon");
    let restarted_at = Instant::now();
    daemon.child = daemon.spawn();
    eventually(|| UnixStream::connect(&daemon.socket).is_ok());
    let fresh =
        Job::start(
            daemon
                .maq()
                .args(["run", "--mem", "2G", "--", "/bin/echo", "fresh started"]),
        );
    eventually(|| {
        status_jobs(&daemon)
            .as_array()
            .is_some_and(|jobs| jobs.len() == 4)
    });
    let jobs = status_jobs(&daemon);
    assert_eq!(jobs[0]["state"], "running");
    assert_eq!(jobs[0]["reservation"], 2 * 1024 * 1024 * 1024u64);
    assert_eq!(jobs[1]["command"][4], "first");
    assert_eq!(jobs[2]["command"][4], "second");
    assert_eq!(jobs[3]["command"][1], "fresh started");
    runner.release();
    assert!(runner.finish().status.success());
    assert!(
        first
            .stderr
            .recv_timeout(Duration::from_millis(200))
            .ok()
            .is_none_or(|line| line.starts_with("maq: waiting"))
    );
    while first.line() != "first started" {}
    assert!(restarted_at.elapsed() >= Duration::from_secs(2));
    first.release();
    assert!(first.finish().status.success());
    while second.line() != "second started" {}
    second.release();
    assert!(second.finish().status.success());
    assert_eq!(fresh.finish().stdout, b"fresh started\n");
}

#[test]
fn two_daemons_race_for_a_stale_socket_without_displacing_the_winner() {
    let mut daemon = Daemon::start();
    daemon.child.kill().expect("kill initial daemon");
    daemon.child.wait().expect("reap initial daemon");
    let mut first = daemon.spawn();
    let mut second = daemon.spawn();
    eventually(|| UnixStream::connect(&daemon.socket).is_ok());
    eventually(|| {
        first.try_wait().expect("poll contender").is_some()
            || second.try_wait().expect("poll contender").is_some()
    });
    let first_status = first.try_wait().expect("poll first");
    let second_status = second.try_wait().expect("poll second");
    let (mut winner, loser) = match (first_status, second_status) {
        (None, Some(status)) => (first, status),
        (Some(status), None) => (second, status),
        outcomes => panic!("expected one listener, got {outcomes:?}"),
    };
    assert_eq!(loser.code(), Some(125));
    assert_eq!(status_jobs(&daemon), serde_json::json!([]));
    winner.kill().expect("stop winning daemon");
    winner.wait().expect("reap winning daemon");
}

#[test]
fn orphan_and_lingering_groups_keep_reservations_until_their_processes_exit() {
    let daemon = Daemon::start();
    for owner_killed in [true, false] {
        let mut job = if owner_killed {
            hold_budget(&daemon)
        } else {
            Job::start(daemon.maq().args([
                "run",
                "--mem",
                &budget_request(),
                "--",
                "/usr/bin/perl",
                "-e",
                concat!(
                    "defined(my $pid = fork()) or die; if ($pid) { exit 42 } ",
                    "close STDOUT; close STDERR; scalar <STDIN>;"
                ),
            ]))
        };
        let mut input = job
            .child
            .as_mut()
            .expect("client")
            .stdin
            .take()
            .expect("input");
        if owner_killed {
            job.signal("-KILL");
        }
        let expected = if owner_killed { "orphan" } else { "lingering" };
        eventually(|| status_jobs(&daemon)[0]["state"] == expected);
        assert!(
            status_jobs(&daemon)[0]["reservation"]
                .as_u64()
                .is_some_and(|value| value > 0)
        );
        let mut child = job.child.take().expect("client");
        eventually(|| child.try_wait().expect("wrapper exit").is_some());
        assert_eq!(
            child.wait().expect("wrapper status").code(),
            if owner_killed { None } else { Some(42) }
        );
        input.write_all(b"release\n").expect("release group");
        eventually(|| status_jobs(&daemon) == serde_json::json!([]));
    }
}

#[test]
fn previous_protocol_connects_and_older_client_exits_125() {
    let daemon = Daemon::start_configured("restart_wait = \"10s\"");
    for (version, response) in [
        (2, "welcome"),
        (1, "welcome"),
        (0, "refused"),
        (3, "refused"),
    ] {
        let mut wire = BufReader::new(UnixStream::connect(&daemon.socket).expect("connect"));
        wire.get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        send_brake_frame(&mut wire, &serde_json::json!({"type":"hello","v":version}));
        let reply = read_brake_frame(&mut wire);
        assert_eq!(reply["type"], response);
        if response == "welcome" {
            assert_eq!(reply["v"], version);
            if version == 1 {
                send_brake_frame(
                    &mut wire,
                    &serde_json::json!({
                        "type":"request","mem":201,"enqueued_at":1,"cwd":"/legacy",
                        "argv":["/bin/true"],"attempt":1,"at_head":false
                    }),
                );
                let accepted = read_brake_frame(&mut wire);
                assert_eq!(accepted["type"], "accepted");
                assert_eq!(accepted["mem"], 201);
                send_brake_frame(&mut wire, &serde_json::json!({"type":"status"}));
                let jobs = read_brake_frame(&mut wire);
                assert_eq!(jobs["jobs"][0]["cwd"], "/legacy");
                assert_eq!(jobs["jobs"][0]["state"], "waiting");
                assert_eq!(read_brake_frame(&mut wire)["type"], "status_end");
            }
        } else {
            assert!(
                reply["message"]
                    .as_str()
                    .expect("refusal")
                    .contains("run maq service install")
            );
        }
    }
    let socket = daemon.dir.join("older.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("old client socket");
    let proxy = std::thread::spawn({
        let path = daemon.socket.clone();
        move || {
            let (client, _) = listener.accept().expect("client");
            let mut client = BufReader::new(client);
            assert_eq!(read_brake_frame(&mut client)["type"], "hello");
            let mut upstream = BufReader::new(UnixStream::connect(path).expect("daemon"));
            send_brake_frame(&mut upstream, &serde_json::json!({"type":"hello","v":0}));
            send_brake_frame(&mut client, &read_brake_frame(&mut upstream));
        }
    });
    let output = daemon
        .maq()
        .env("MAQ_SOCKET", &socket)
        .args(["run", "--mem", "1G", "--", "/bin/echo", "must not run"])
        .output()
        .expect("old client against real daemon");
    proxy.join().expect("old client proxy");
    fs::remove_file(socket).expect("remove socket");
    assert_eq!(output.status.code(), Some(125));
    assert_eq!(output.stdout, [0u8; 0]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("run maq service install"));
}

#[test]
fn argv_and_cwd_keep_their_bytes_in_json_and_escaped_text() {
    let daemon = Daemon::start();
    let holder = hold_budget(&daemon);
    let cwd = daemon.dir.join("cwd 雪");
    fs::create_dir(&cwd).expect("byte cwd");
    let bytes: Vec<_> = (1..=255).collect();
    let mut waiting = Job::start(
        daemon
            .maq()
            .current_dir(&cwd)
            .args(["run", "--mem", "1G", "--", "/bin/echo"])
            .arg(std::ffi::OsString::from_vec(bytes.clone()))
            .arg("valid 雪\t\\xFF"),
    );
    assert!(waiting.line().starts_with("maq: waiting"));
    let jobs = status_jobs(&daemon);
    let job = &jobs[1];
    let mut expected_hex = String::new();
    for byte in bytes {
        write!(expected_hex, "{byte:02x}").expect("write hex");
    }
    assert_eq!(job["command"][1]["hex"], expected_hex);
    assert_eq!(job["command"][2], "valid 雪\t\\xFF");
    assert!(job["cwd"].as_str().unwrap_or_default().ends_with("/cwd 雪"));
    let mut raw = BufReader::new(UnixStream::connect(&daemon.socket).expect("tagged cwd peer"));
    raw.get_ref()
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    send_brake_frame(&mut raw, &serde_json::json!({"type":"hello","v":2}));
    assert_eq!(read_brake_frame(&mut raw)["type"], "welcome");
    send_brake_frame(
        &mut raw,
        &serde_json::json!({
            "type":"request","mem":1_073_741_824,"enqueued_at":1,"cwd":{"hex":"2f64ff"},
            "argv":["tagged cwd fixture"],"attempt":1,"at_head":false
        }),
    );
    assert_eq!(read_brake_frame(&mut raw)["type"], "accepted");
    assert_eq!(
        status_jobs(&daemon)[1]["cwd"],
        serde_json::json!({"hex":"2f64ff"})
    );
    let text = daemon.maq().arg("status").output().expect("text status");
    let text = String::from_utf8(text.stdout).expect("UTF-8 status");
    assert!(text.contains(r#"b"\x2f\x64\xff""#), "{text}");
    assert_eq!(text.lines().count(), 4, "{text}");
    waiting.release();
    waiting.signal("-TERM");
    assert_eq!(waiting.finish().status.code(), Some(143));
    drop(holder);
    fs::remove_dir(cwd).expect("remove byte cwd");
}

#[test]
fn client_keeps_waiting_when_it_receives_an_unknown_reason() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("wait.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("fake daemon");
    let job = Job::start(daemon.maq().env("MAQ_SOCKET", &path).args([
        "run",
        "--mem",
        "1G",
        "--",
        "/usr/bin/true",
    ]));
    let (wire, _) = listener.accept().expect("client");
    wire.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    let mut wire = BufReader::new(wire);
    let hello = read_brake_frame(&mut wire);
    send_brake_frame(
        &mut wire,
        &serde_json::json!({"type":"welcome","v":hello["v"]}),
    );
    assert_eq!(read_brake_frame(&mut wire)["type"], "request");
    send_brake_frame(
        &mut wire,
        &serde_json::json!({
            "type":"state","state":"waiting","reason":"future_reason","position":1,"need":1,"free":0
        }),
    );
    assert_eq!(job.line(), "maq: waiting");
    job.signal("-TERM");
    assert_eq!(read_brake_frame(&mut wire)["type"], "cancel");
    assert_eq!(job.finish().status.code(), Some(143));
    fs::remove_file(path).expect("remove fake socket");
}

#[test]
fn a_failed_start_announcement_redeclares_without_running_the_command_twice() {
    let daemon = Daemon::start();
    let path = daemon.dir.join("start.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("fake daemon");
    let job = Job::start(daemon.maq().env("MAQ_SOCKET", &path).args([
        "run",
        "--mem",
        "1G",
        "--",
        "/bin/echo",
        "ran once",
    ]));
    let mut wire = connect_fake_peer(&listener);
    let initial = read_brake_frame(&mut wire);
    assert_eq!(initial["type"], "request");
    // Closing the daemon's entire connection as one operation after buffering
    // the Grant leaves the client with a readable Grant and a dead write path.
    let client_pid = job.child.as_ref().expect("client").id();
    assert!(
        Command::new("/bin/kill")
            .args(["-STOP", &client_pid.to_string()])
            .status()
            .expect("suspend client")
            .success()
    );
    send_brake_frame(
        &mut wire,
        &serde_json::json!({"type":"grant","id":4,"nice":0}),
    );
    drop(wire);
    assert!(
        Command::new("/bin/kill")
            .args(["-CONT", &client_pid.to_string()])
            .status()
            .expect("resume client")
            .success()
    );

    let mut wire = connect_fake_peer(&listener);
    let declaration = read_brake_frame(&mut wire);
    assert_eq!(declaration["type"], "redeclare");
    assert_eq!(declaration["enqueued_at"], initial["enqueued_at"]);
    assert_eq!(declaration["attempt"], 1);
    assert!(declaration["pgid"].is_null());
    send_brake_frame(
        &mut wire,
        &serde_json::json!({"type":"grant","id":5,"nice":0}),
    );
    assert_eq!(read_brake_frame(&mut wire)["type"], "started");
    assert_eq!(read_brake_frame(&mut wire)["type"], "done");
    send_brake_frame(&mut wire, &serde_json::json!({"type":"finished","peak":0}));
    let output = job.finish();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"ran once\n");
    fs::remove_file(path).expect("remove fake socket");
}

#[test]
fn running_redeclarations_preserve_recorded_order_despite_a_reversed_reconnect() {
    let daemon = Daemon::start_configured(
        "restart_wait = \"5s\"\ncliff_compressor_ratio = 0.00001\ncliff_kill_interval = \"0s\"",
    );
    let mut wires = Vec::new();
    for (pgid, index) in [(2002, 2), (2001, 1)] {
        let mut wire = BufReader::new(UnixStream::connect(&daemon.socket).expect("connect"));
        wire.get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        send_brake_frame(&mut wire, &serde_json::json!({"type":"hello","v":2}));
        assert_eq!(read_brake_frame(&mut wire)["type"], "welcome");
        send_brake_frame(
            &mut wire,
            &serde_json::json!({
                "type":"redeclare","mem":1024,"enqueued_at":0,"argv":["fake"],"cwd":"/",
                "attempt":1,"at_head":false,"pgid":pgid,"started_at":10,"cliff_control":true,
                "start_order":{"epoch":1,"index":index}
            }),
        );
        assert_eq!(read_brake_frame(&mut wire)["type"], "accepted");
        assert_eq!(read_brake_frame(&mut wire)["type"], "started_recorded");
        wires.push(wire);
    }
    // The newer, second-recorded job reconnected first. It must be the victim.
    // The fake peers never acknowledge readiness or signal any process group.
    assert_eq!(read_brake_frame(&mut wires[0])["type"], "prepare_group");
}

#[test]
fn waiting_redeclarations_preserve_order_when_enqueue_times_tie() {
    let daemon = Daemon::start_configured("restart_wait = \"10s\"");
    let mut connections = Vec::new();
    for (name, index) in [("second", 2), ("first", 1)] {
        let mut wire = BufReader::new(UnixStream::connect(&daemon.socket).expect("connect"));
        wire.get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        send_brake_frame(&mut wire, &serde_json::json!({"type":"hello","v":2}));
        assert_eq!(read_brake_frame(&mut wire)["type"], "welcome");
        send_brake_frame(
            &mut wire,
            &serde_json::json!({
                "type":"redeclare","mem":1024,"enqueued_at":10,"argv":[name],"cwd":"/",
                "attempt":1,"at_head":false,"enqueue_order":{"epoch":1,"index":index}
            }),
        );
        assert_eq!(read_brake_frame(&mut wire)["type"], "accepted");
        connections.push(wire);
    }
    let jobs = status_jobs(&daemon);
    assert_eq!(jobs[0]["command"][0], "first");
    assert_eq!(jobs[1]["command"][0], "second");
}

#[test]
fn help_prints_every_command_and_usage_errors_exit_125() {
    let help = Command::new(MAQ)
        .arg("--help")
        .output()
        .expect("invoke maq");
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    let text = String::from_utf8(help.stdout).expect("help UTF-8");
    for command in ["run", "status", "service", "daemon"] {
        assert!(text.contains(command), "{command}: {text}");
    }
    let run_help = Command::new(MAQ)
        .args(["run", "--help"])
        .output()
        .expect("invoke maq");
    assert_eq!(run_help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&run_help.stdout).contains("--mem"));
    for args in [
        &[][..],
        &["turbo"][..],
        &["run", "/usr/bin/true"][..],
        &["run", "--"][..],
        &["status", "--yaml"][..],
        &["service"][..],
    ] {
        let output = Command::new(MAQ)
            .args(args)
            .env("MAQ_SOCKET", "/nonexistent/maq.sock")
            .output()
            .expect("invoke maq");
        assert_eq!(output.status.code(), Some(125), "{args:?}");
        let stderr = String::from_utf8(output.stderr).expect("diagnostic UTF-8");
        assert!(
            !stderr.is_empty() && stderr.lines().all(|line| line.starts_with("maq:")),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn service_install_takes_the_log_from_the_option_then_the_config() {
    let daemon = Daemon::start();
    let config = daemon
        .dir
        .join("Library/Application Support/maq/config.toml");
    let install = |args: &[&str]| {
        daemon
            .maq()
            .env("HOME", &daemon.dir)
            .env("MAQ_SERVICE_DRY_RUN", "1")
            .args(["service", "install"])
            .args(args)
            .output()
            .expect("maq service install")
    };
    let plist = daemon.dir.join("Library/LaunchAgents/maq.plist");
    let named = |log: &str| {
        let text = fs::read_to_string(&plist).expect("plist");
        let path = daemon.dir.join(log);
        text.contains(&format!(
            "<key>StandardErrorPath</key>\n    <string>{}</string>",
            path.display()
        )) && text.contains(&format!(
            "<string>--log</string>\n        <string>{}</string>",
            path.display()
        ))
    };
    fs::write(&config, "log_file = \"~/from-config/maq.log\"").expect("write config");
    assert!(install(&[]).status.success());
    assert!(named("from-config/maq.log"));
    assert!(
        install(&["--log", "~/from-option/maq.log"])
            .status
            .success()
    );
    assert!(named("from-option/maq.log"));
    for invalid in [&["--log", "relative.log"][..], &["--purge", "--log"][..]] {
        assert_eq!(install(invalid).status.code(), Some(125), "{invalid:?}");
    }
    fs::write(&config, "log_file = \"relative.log\"").expect("write config");
    let output = install(&[]);
    assert_eq!(output.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&output.stderr).contains("config.toml"));
    assert!(
        named("from-option/maq.log"),
        "a failed install leaves the plist"
    );
    let _ = fs::remove_file(&config);
    let _ = fs::remove_file(&plist);
    let _ = fs::remove_dir(daemon.dir.join("Library/LaunchAgents"));
    for directory in [
        "from-config",
        "from-option",
        "Library/Logs/maq",
        "Library/Logs",
    ] {
        let _ = fs::remove_dir(daemon.dir.join(directory));
    }
}
