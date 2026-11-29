#!/usr/bin/env python3
"""maq brake load test (knowledge/playbooks/load-test-the-brake.md), with safety stops.

Run from the repository root after `cargo build --locked`:
    python3 scripts/load-test-brake.py --profile balanced --hog 5 --max-hogs 9 \\
        --skip-outside --stop-ncc 0.55 --stop-for 2
The stop options set when every hog is terminated; keep them clear of the red zone (nc/c 0.52).
Ctrl-C at any time: every hog and the dev daemon get SIGTERM.
"""
import argparse, json, os, re, signal, subprocess, sys, tempfile, time

HOG = r'''import os, sys, time
pages = [bytearray(os.urandom(16 << 20)) for _ in range(int(sys.argv[1]) * 64)]
while True:
    for chunk in pages:
        for offset in range(0, len(chunk), 16384):
            chunk[offset] ^= 1
    time.sleep(0.2)'''

_STOP_NCC, STOP_COMP, STOP_SWAPDISK = 0.67, 0.80, 16 << 30
GiB = 1 << 30

ap = argparse.ArgumentParser()
ap.add_argument("--victim", type=int, default=6)
ap.add_argument("--hog", type=int, default=4)
ap.add_argument("--max-hogs", type=int, default=6)
ap.add_argument("--settle", type=int, default=30, help="seconds to watch after each hog")
ap.add_argument("--profile")
ap.add_argument("--outside-push", action="store_true")
ap.add_argument("--stop-ncc", type=float, default=0.67)
ap.add_argument("--stop-for", type=int, default=3)
ap.add_argument("--skip-outside", action="store_true")
ap.add_argument("--resume-wait", type=int, default=400)
args = ap.parse_args()
STOP_NCC = args.stop_ncc

maq = os.path.abspath("target/debug/maq")
if not os.access(maq, os.X_OK):
    sys.exit("build first: cargo build --locked")
scratch = tempfile.mkdtemp(prefix="maq-brake.", dir="/tmp")
env = dict(os.environ, MAQ_SOCKET=f"{scratch}/maq.sock")
env.pop("MAQ_JOB", None); env.pop("CI", None)
dlog = f"{scratch}/daemon.log"
trace = open(f"{scratch}/trace.tsv", "w")
trace.write("t\tphase\tncc\tlevel\tcomp_ratio\tswap_disk_free_gib\tjobs\tapp_gb\tcompressed_gb\tcache_gb\twired_gb\tswap_used_gb\n")
procs = []  # (label, Popen, kind)
t0 = time.time()
phase = "start"
findings = []
low_since = None
min_ncc = None


def say(msg):
    line = f"[{time.time()-t0:6.1f}s] {msg}"
    print(line, flush=True)
    findings.append(line)


def readings():
    ncc = level = None; comp = 0.0; sd = None
    try:
        with open(dlog, errors="replace") as f:
            lines = f.readlines()[-200:]
    except FileNotFoundError:
        return None, None, 0.0, None
    for l in reversed(lines):
        if ncc is None and (m := re.search(r"pressure nc/c=([\d.]+).*level=(\w+)", l)):
            ncc, level = float(m.group(1)), m.group(2)
        if sd is None and "cliff counters=" in l:
            g = dict((k, int(v)) for k, v in re.findall(r"(\w+): (-?\d+)", l.split("delta=")[0]))
            comp = max(g["segments"] / g["segment_limit"], g["compressed_pages"] / g["compressed_page_limit"])
            sd = g["swap_free_bytes"] + g["vm_disk_free_bytes"]
        if ncc is not None and sd is not None:
            break
    return ncc, level, comp, sd


def status():
    out = subprocess.run([maq, "status", "--json"], env=env, capture_output=True, text=True)
    try:
        return json.loads(out.stdout)
    except json.JSONDecodeError:
        return []


def label_of(job):
    cmd = job.get("command", [])
    return cmd[-1] if cmd else "?"


def activity():
    out = subprocess.run(["vm_stat"], capture_output=True, text=True).stdout
    pages = {k.strip(): int(v.strip(" .")) for k, v in re.findall(r"^([^:\n]+):\s+(\d+)\.", out, re.M)}
    gb = lambda key: pages.get(key, 0) * 16384 / 1e9
    swap = subprocess.run(["sysctl", "-n", "vm.swapusage"], capture_output=True, text=True).stdout
    used = re.search(r"used = ([\d.]+)M", swap)
    return (
        gb("Anonymous pages") - gb("Pages purgeable"),
        gb("Pages occupied by compressor"),
        gb("File-backed pages") + gb("Pages purgeable"),
        gb("Pages wired down"),
        float(used.group(1)) * 1048576 / 1e9 if used else 0.0,
    )


def sample():
    ncc, level, comp, sd = readings()
    jobs = status()
    js = ",".join(f"{label_of(j)}={j['state']}" for j in jobs)
    act = "\t".join(f"{v:.2f}" for v in activity())
    trace.write(f"{time.time()-t0:.1f}\t{phase}\t{ncc}\t{level}\t{comp:.3f}\t{(sd or 0)/GiB:.1f}\t{js}\t{act}\n")
    trace.flush()
    global min_ncc
    if ncc is not None and (min_ncc is None or ncc < min_ncc):
        min_ncc = ncc
    global low_since
    if ncc is not None and ncc < STOP_NCC:
        low_since = low_since or time.time()
        if time.time() - low_since >= args.stop_for:
            abort(f"nc/c below {STOP_NCC} for {args.stop_for} s (now {ncc:.2f})")
    else:
        low_since = None
    if level == "Critical":
        abort("pressure level critical")
    if comp >= STOP_COMP:
        abort(f"compressor ratio {comp:.2f} >= {STOP_COMP}")
    if sd is not None and sd < STOP_SWAPDISK:
        abort(f"free swap+disk {sd/GiB:.1f} GiB < 16")
    for label, p, kind in procs:
        if kind == "outside" and p.poll() is None:
            st = subprocess.run(["ps", "-o", "state=", "-p", str(p.pid)], capture_output=True, text=True).stdout.strip()
            if st.startswith("T"):
                say(f"FAIL: outside process {label} (pid {p.pid}) is stopped, state {st}")
    return ncc, jobs


def cleanup():
    for label, p, kind in procs:
        if p.poll() is None:
            p.send_signal(signal.SIGTERM)
    for label, p, kind in procs:
        try:
            p.wait(timeout=20)
        except subprocess.TimeoutExpired:
            p.kill()


def abort(why):
    say(f"SAFETY STOP: {why}; terminating every hog")
    finish(1)


def finish(code):
    cleanup()
    say(f"lowest nc/c seen: {min_ncc}")
    if daemon.poll() is None:
        daemon.send_signal(signal.SIGTERM)
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()
    with open(f"{scratch}/findings.txt", "w") as f:
        f.write("\n".join(findings) + "\n")
    print(f"\nartifacts: {scratch}\n  trace.tsv  daemon.log  findings.txt  <label>.stderr")
    sys.exit(code)


def start_queue(label, gib, wait=120):
    err = open(f"{scratch}/{label}.stderr", "w")
    p = subprocess.Popen(
        [maq, "run", "--mem", f"{gib}G", "--", "python3", "-c", HOG, str(gib), label],
        env=env, stderr=err, stdout=subprocess.DEVNULL,
    )
    procs.append((label, p, "queue"))
    deadline = time.time() + wait
    while time.time() < deadline:
        _, jobs = sample()
        if any(label_of(j) == label and j["state"] == "running" for j in jobs):
            say(f"{label} ({gib} GiB) running")
            return p
        time.sleep(1)
    say(f"{label} not running after 120 s; states: {[(label_of(j), j['state']) for j in status()]}")
    return p


def start_outside(label, gib):
    p = subprocess.Popen(["python3", "-c", HOG, str(gib), label], stdout=subprocess.DEVNULL)
    procs.append((label, p, "outside"))
    say(f"outside {label} ({gib} GiB) pid {p.pid}")
    return p


def watch(seconds, until=None):
    end = time.time() + seconds
    while time.time() < end:
        ncc, jobs = sample()
        if until and until(jobs):
            return jobs
        time.sleep(1)
    return status()


signal.signal(signal.SIGINT, lambda *_: (say("interrupted"), finish(130)))
daemon = subprocess.Popen([maq, "daemon"] + (["--profile", args.profile] if args.profile else []), env=env, stderr=open(dlog, "w"))
time.sleep(4)
ncc, level, comp, sd = readings()
say(f"profile {args.profile or 'config default'}; stop below nc/c {STOP_NCC} for {args.stop_for} s")
say(f"baseline nc/c={ncc} level={level} compressor={comp:.2f} swap+disk free={(sd or 0)/GiB:.0f} GiB")
if ncc is None or ncc < 2.0 or level != "Normal":
    say("baseline too close to pressure; close heavy apps and retry")
    finish(2)

# Phase 1: queue hogs until the brake freezes one.
phase = "queue"
start_queue("oldest", args.victim)
frozen_at = None
outside_push = False
for i in range(1, args.max_hogs + 1):
    if not outside_push:
        p = start_queue(f"hog{i}", args.hog, wait=15)
        if not any(label_of(j) == f"hog{i}" and j["state"] == "running" for j in status()):
            p.send_signal(signal.SIGTERM)
            if not args.outside_push:
                say(f"hog{i} waits (budget or pressure gate, see its stderr); no more load")
                watch(args.settle, until=lambda js: any(j["state"] == "frozen" for j in js))
                break
            say(f"budget full: hog{i} withdrawn; the rest of the load comes from outside the queue")
            outside_push = True
    if outside_push:
        start_outside(f"push{i}", args.hog)
    jobs = watch(args.settle, until=lambda js: any(j["state"] == "frozen" for j in js))
    if any(j["state"] == "frozen" for j in jobs):
        frozen_at = i
        break
if frozen_at is None:
    say(f"no freeze after {args.max_hogs} hogs; nc/c={readings()[0]}. Retry with --hog larger or more hogs")
else:
    phase = "frozen"
    jobs = watch(25)  # past the 20 s freeze interval: a second freeze would show here
    frozen = [label_of(j) for j in jobs if j["state"] == "frozen"]
    running = [label_of(j) for j in jobs if j["state"] == "running"]
    say(f"frozen={frozen} running={running}")
    say("PASS: oldest never frozen" if "oldest" not in frozen else "FAIL: oldest frozen")
    newest = f"hog{frozen_at}"
    say("PASS: newest frozen first" if newest in frozen else f"FAIL: expected {newest} frozen")
    for j in jobs:
        if j["state"] == "frozen":
            say(f"{label_of(j)} reservation={j['reservation']/GiB:.2f} GiB footprint={(j.get('footprint') or 0)/GiB:.2f} GiB")
    # Phase 2: terminate the running hogs (not oldest), watch frozen jobs resume oldest first.
    phase = "resume"
    for label, p, kind in procs:
        if (label in running and label != "oldest") or (kind == "outside" and p.poll() is None):
            p.send_signal(signal.SIGTERM)
            say(f"terminated {label}")
    order, seen = [], set(frozen)
    end = time.time() + args.resume_wait
    while time.time() < end and seen:
        _, js = sample()
        for j in js:
            if label_of(j) in seen and j["state"] == "running":
                seen.discard(label_of(j)); order.append(label_of(j))
                say(f"resumed {label_of(j)}")
        time.sleep(1)
    expected = sorted(frozen, key=lambda s: int(s[3:]))
    say(f"resume order {order}, expected {expected}: {'PASS' if order == expected else 'CHECK'}")
    if seen:
        say(f"still frozen after {args.resume_wait} s: {sorted(seen)}")

cleanup(); procs.clear()
watch(20)
if args.skip_outside:
    finish(0)

# Phase 3: oldest alone, hogs outside the queue.
phase = "outside"
start_queue("oldest", args.victim)
n = (frozen_at or args.max_hogs) + 1
for i in range(1, n + 1):
    start_outside(f"out{i}", args.hog)
    watch(args.settle)
jobs = status()
st = {label_of(j): j["state"] for j in jobs}
say("PASS: oldest still running with outside load" if st.get("oldest") == "running" else f"FAIL: oldest is {st.get('oldest')}")
def is_stopped(p):
    out = subprocess.run(["ps", "-o", "state=", "-p", str(p.pid)], capture_output=True, text=True)
    return out.stdout.strip().startswith("T")


outside_stopped = [l for l, p, k in procs if k == "outside" and p.poll() is None and is_stopped(p)]
say("PASS: no outside process stopped" if not outside_stopped else f"FAIL: stopped {outside_stopped}")
finish(0)
