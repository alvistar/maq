---
type: Playbook
title: "Load-test the brake and the cliff without harming the Mac"
description: "Drive nc/c down with incompressible memory hogs to watch maq freeze, resume and kill, as the Buck2 prototype did."
tags:
- brake
- cliff
- load
- test
- memory
sources: []
code_refs:
- src/client.rs
- src/daemon.rs
- src/queue.rs
- tests/run_daemon.rs
- scripts/load-test-brake.py
last_updated: 2026-11-29
stale_after: 2027-05-28
---

# Load-test the brake and the cliff without harming the Mac

## Context
The brake must be seen acting on a real Mac; compressible test memory never reaches pressure. The method comes from [the Buck2 prototype](https://github.com/alvistar/guardrails/issues/14).

## Steps
1. Allocate incompressible memory (random bytes, e.g. `os.urandom`) in jobs started through `maq run`: one 6 GiB victim that keeps writing its pages, then three 4 GiB hogs.
2. On the 48 GiB Mac this pushed nc/c to 0.71 (level 2) on 2026-11-28.
3. Watch `maq status` and the `maq:` lines: newest frozen first, oldest never.
4. A frozen job's memory left RAM in about 16 s in the prototype.

## Gotchas
- Pressure from processes outside the queue looks the same to nc/c; close other heavy apps first.
- Do not drive the real cliff on a work machine: macOS stalls rather than killing at random.
- nc/c can fall from above 1.0 to 0.67 in one or two seconds (2026-11-29, 48 GiB Mac), faster than the brake's 5 s average. A stop on one sample under 0.67 fires before any freeze; the script stops only after 3 s under it.
- Green is not "no swap": macOS compresses and swaps a hog's colder pages while the level stays green. Compare the trace's compressed and swap columns, not only the colour.
- Admission comes first: once the queue's budget is full, more hogs wait (`waiting for memory`) and the brake has nothing to do. Hogs large enough to fill the budget in few jobs (5 GiB on 48 GiB) reach the brake; small ones (3 GiB) may not.
- A freeze lowers nc/c only after the frozen job's memory leaves RAM (about 16 s in the prototype). Watching a resume therefore means tens of seconds of pressure-driven swap; on a work Mac, leave the resume order to the tests.

## Verify

`scripts/load-test-brake.py` runs the three phases below with safety stops and writes a trace, with the numbers Activity Monitor shows beside nc/c; its docstring and `--help` give the options. Pass `--profile` to test one profile: the stop options must sit between the profile's freeze ratio and the red zone, or the script stops before the brake can act. It is what the 2026-11-29 run used ([issue 4](https://github.com/alvistar/maq/issues/4#issuecomment-7252669770)). The manual steps follow.

On an idle test Mac, build the development binary and start a separate daemon.
Run this in a shell that stays open for the test.

```sh
cargo build --locked
scratch=$(mktemp -d /tmp/maq-brake.XXXXXX)
export MAQ_SOCKET="$scratch/maq.sock"
unset MAQ_JOB CI
maq_bin="$PWD/target/debug/maq"
"$maq_bin" daemon 2>"$scratch/daemon.log" &
daemon_pid=$!
hog='import os, sys, time; pages = [bytearray(os.urandom(16 << 20)) for _ in range(int(sys.argv[1]) * 64)]
while True:
    for chunk in pages:
        for offset in range(0, len(chunk), 16384):
            chunk[offset] ^= 1
    time.sleep(0.2)'
"$maq_bin" run --mem 6G -- python3 -c "$hog" 6 oldest &
oldest=$!
```

After each launch, wait for `maq status` to show it running before starting another.
From the same shell start up to three hogs, one at a time. Stop adding load as soon
as a freeze is observed. Check the log between launches.

```sh
"$maq_bin" run --mem 4G -- python3 -c "$hog" 4 first &
first=$!
"$maq_bin" status
tail -n 6 "$scratch/daemon.log"
```

Repeat with labels `second` and `third`, keeping the wrapper PID of each launch.
Observe `maq status --json` and the wrappers' stderr. The newest running queue job
freezes first and `oldest` continues. Compare its frozen reservation against the
last running snapshot. Terminate the hogs that induced pressure and observe the
remaining frozen jobs resume in start order, where recovery allows it.

Repeat with only `oldest` in the queue and start the smaller hogs directly, one
at a time. Capture each outside PID with `$!` and inspect it with
`ps -o pid,pgid,state,command -p "$outside_pid"`. No outside process should enter
state `T`, and `oldest` should stay running. Clean up the test processes with
TERM addressed to each recorded wrapper or outside PID. Then stop the development
daemon with `kill -TERM "$daemon_pid"`.

Stop the load if nc/c reaches 0.67, pressure goes critical, or the compressor
or swap readings approach the cliff thresholds in [the spec](../../SPEC.md).
If the initial readings are already close to those limits, leave the load run
for a quieter Mac. Record the host, the pressure trace, and the status and signal
observations with the test result.

## Debug
Nothing freezes → only one queue job runs (the oldest is never frozen).

## Related
- [architecture](/architecture/architecture.md) — brake and cliff components
- [read-macos-memory-counters](/playbooks/read-macos-memory-counters.md) — what the numbers mean
