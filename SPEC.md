# maq v1 — specification

`maq` (memory-aware queuer) is one machine-wide queue for long commands on one Mac. Many coding agents
start their tests, model checks and builds through it; it starts each one when its declared memory fits a
fixed memory budget and the Mac is not under memory pressure, freezes the newest jobs when pressure rises,
and kills one of its own jobs only at the cliff. `q` in `alvistar/guardrails` is its thin client.

Every decision below comes from the wayfinder map
[Wayfinder: memory-based admission behind q on macOS](https://github.com/alvistar/guardrails/issues/3);
each section names the ticket that holds the reasons and the rejected options. Terms follow
`GLOSSARY.md` (Queue, Admission, Grant, Memory request, Reservation,
Memory budget, Pressure gate, Brake, Cliff, Orphan).

## 1. Scope

- **In:** the `maq` binary (daemon, `maq run`, `maq status`, `maq service`), its config, its Homebrew
  release; the `q` client's new form in `alvistar/guardrails`.
- **Platform:** macOS on Apple Silicon only (`aarch64-apple-darwin`). No Linux build.
- **Out:** installing maq from `q-setup` and moving machines off pueue (own effort); Linux (CI runs
  commands directly); any CPU limit; any per-process-tree memory cap (macOS has none).

## 2. What maq promises

1. It grants no job while the pressure gate is closed.
2. It grants no job whose memory request does not fit the free part of the memory budget.
3. It freezes and kills only queue jobs. It protects the oldest running job when it authorizes a
   freeze (§10) or selects a cliff victim (§11).
4. It kills a job only at the cliff, at most twice per command.

Admission is decided when the daemon issues the Grant. The caller can spawn the command after the
next pressure sample, using the Grant it already holds. Swap stays possible when processes outside
the queue cause it or when a queue job grows past its request after a Grant. The brake (§10) responds
when that growth causes memory pressure. ([macOS go or no-go for dynamic slots](https://github.com/alvistar/guardrails/issues/7))

## 3. Commands

**Command line.** clap parses it. `--help` and `--version` print to stdout and exit 0; a usage error
prints to stderr, each line prefixed `maq:`, and exits 125.

### `maq run [--mem <n>G|<n>M] -- <command> [args…]`

1. Connects to the daemon, sends `hello` and `request`, waits for a **Grant**.
2. On the grant, starts the command itself in a new process group, with the caller's cwd, environment,
   TTY and separate stdout/stderr, and sends `started{pgid}`.
3. Waits for the command and sends `done{exit, peak}`.

`--mem`: binary units, suffix required (`6G` = 6 GiB, `512M` = 512 MiB); a bare number or other form
exits 125. No flag: the daemon's default request (4G) and a `maq:` warning on stderr. One memory request
per command: `--mem 12G -- ./rules.sh -j 3` declares the sum of what the script runs.
([Memory request…](https://github.com/alvistar/guardrails/issues/15))

**Nesting.** `maq run` sets `MAQ_JOB=<id>` in the command's environment. A `maq run` (or `q`) that finds
`MAQ_JOB` set, or `CI=true`, runs the command directly, without the daemon.

**Daemon down.** `maq run` retries the socket for 30 s, then exits 125 with
`maq: daemon did not respond, run maq service install`. It never runs a command without a grant.

**Priority.** If config `nice` > 0, `maq run` applies `setpriority` to the command before exec. Default 0
(no change). No `taskpolicy`. ([CPU…](https://github.com/alvistar/guardrails/issues/21))

### `maq status [--json]`

Lists the queue: id, state (`waiting`, `running`, `frozen`, `orphan`, `lingering`), memory request, reservation,
current footprint, wait time in milliseconds, attempt, cwd, command. A granted job holds its
reservation while it waits to report `started`. A cliff victim appears as running while its client
confirms the group has exited. `--json` gives the same fields plus `cpu_seconds`
(user + system time summed over the job's process group, evidence only). If the most recent read
failed, the job keeps its last reservation and the current footprint and CPU time are unavailable.

### `maq service install [--log <path>] [--purge] | uninstall [--purge]`

`install` writes `~/Library/LaunchAgents/maq.plist` (label `maq`, `RunAtLoad`, `KeepAlive`, program
`/opt/homebrew/bin/maq daemon --log <log>`, `StandardErrorPath` and `StandardOutPath` at `<log>`, a
directory `install` creates) and loads it. `<log>` is `--log`, else the config's `log_file` (§12), with
`~/` expanded because launchd expands neither `~` nor `$HOME`; so `install` reads the config and fails
on an invalid one. When the plist named another log, or on `uninstall`, maq asks on a terminal whether
to delete that log and its `.1`; without a terminal it keeps them and says where; `--purge` deletes
them without asking. A loaded agent is reloaded:
`bootout`, wait until `launchctl print` no longer finds it, then `bootstrap` with retries, because
`kickstart -k` restarts the definition launchd already holds. If `bootstrap` still fails, nothing is
loaded and `install` exits non-zero saying so. Idempotent; safe with jobs running (§7). `uninstall` unloads and removes the plist. An empty lock file in the user's maq
support directory serializes the service commands. Upgrade: `brew upgrade maq && maq service install`.
([Daemon…](https://github.com/alvistar/guardrails/issues/16))

### `maq daemon [--profile <name>]`

The daemon itself, run by launchd as the user (never root). `--profile` chooses the profile (§12) and wins
over the config's `profile` key; an unknown name is a usage error. An invalid `profile` key in the file still fails startup.

## 4. Exit codes and stderr of `maq run`

| Code | Meaning |
|---|---|
| command's own | the command ended normally |
| 125 | maq could not start the command: daemon down 30 s, invalid `--mem`, protocol version not accepted, or a usage error |
| 126 / 127 | command not executable / not found |
| 128+n | the command died of signal n, or `maq run` left the queue on signal n while waiting |
| 137 | the command was killed at the cliff twice; last line `maq: killed at the cliff 2 times, not retrying` |

A clash with the command's own codes is accepted; every maq line on stderr starts with `maq:`.

**stderr lines.** One line at each state change with its reason: waiting for memory
(`maq: waiting for memory: need 6G, 2G free in budget`), waiting for the pressure gate, waiting for
the brake, waiting behind the head, or waiting for job measurements after a read fails; granted;
frozen; resumed; killed at the cliff; requeued. While waiting or frozen, one heartbeat
every 60 s (elapsed time, position). Nothing while running normally. If stderr is backed up,
brake control continues and the next available notice reports skipped lines. At the end, when it applies:
`maq: peak X > request Y`. The reported peak is the highest sampled process-group footprint or
the command's kernel-recorded lifetime footprint peak, whichever is greater. The warning is best
effort if the daemon is paused or otherwise misses the client's completion deadline. In that case
the client uses the command's lifetime peak when available.
([Wire protocol…](https://github.com/alvistar/guardrails/issues/20))

## 5. Signals in `maq run`

For INT, TERM and HUP:

- **Waiting** (also between attempts): send `cancel`, exit 128+n.
- While waiting for a cliff victim's group to exit, close the session and exit 128+n.
- **Running:** forward the signal to the command's process group, wait, exit with the command's code.
- **Frozen:** forward the signal, then SIGCONT so it is delivered; the daemon does not freeze a job that
  is exiting.
- Before forwarding the first signal, `maq run` declines further brake actions and asks the
  daemon to mark the job as exiting. It forwards after acknowledgement. If the session fails
  or the acknowledgement times out, the client closes the control path and forwards locally.
- A second INT, TERM or HUP addressed to `maq run` while the command exits sends SIGKILL to the group.
- When the caller owns the foreground of its controlling TTY, `maq run` gives that foreground
  to the command's process group while it runs. Keyboard Ctrl-C then reaches the command's
  group directly through the terminal.
- Ctrl-Z is unsupported in v1. It stops the foreground command, while `maq run` keeps waiting
  and the job keeps its reservation.

## 6. Wire protocol

Unix socket `~/Library/Application Support/maq/maq.sock`, mode 0600, newline-delimited JSON, one object
per line with a `type` field. The daemon checks the peer's uid with `getpeereid` and refuses others.

Client → daemon:

| type | fields |
|---|---|
| `hello` | `v` (integer protocol version) |
| `request` | `mem` (bytes, or null or absent to use the default), `enqueued_at` (Unix time in milliseconds), `cwd`, `argv`, `attempt`, `at_head`, `previous_peak` (only on a cliff retry) |
| `started` | `pgid`, optional `control` for brake actions and `cliff_control` for cliff actions |
| `group_ready` | `serial` |
| `group_controlled` | `serial`, `applied` |
| `exiting` | — |
| `exit_thawed` | — |
| `redeclare` | same fields as `request`, plus the known `enqueue_order`; running clients add `pgid`, `started_at` (Unix milliseconds), the known `start_order`, `cliff_control` if supported, and `exiting` when forwarding an exit signal |
| `done` | `exit`, `peak` |
| `cancel` | — |
| `status` | — |

Daemon → client:

| type | fields |
|---|---|
| `welcome` | `v` |
| `accepted` | `mem` (the resolved request in bytes), `enqueue_order`, `previous_peak` (the prior attempt's combined peak on a cliff retry) |
| `state` | `state`, `reason`, `position`, `need`, `free` (drives the `maq:` lines) |
| `grant` | `id` (the job id for `MAQ_JOB`), `nice` (the configured priority adjustment) |
| `started_recorded` | `order` (daemon-recorded order of the running group's start) |
| `finished` | `peak` (the highest sampled group footprint or the peak reported in `done`) |
| `status` | `jobs` (entries from the queue snapshot, in display order) |
| `status_end` | — |
| `refused` | `message` |
| `prepare_group` | `serial` |
| `control_group` | `serial`, `action` (`freeze` or `resume`), `expires` (machine-wide monotonic clock, ns) |
| `frozen_heartbeat` | `elapsed` (seconds), `position` (in resume order) |
| `exit_acknowledged` | — |
| `cliff_kill` | `serial`, `attempt`, `max_attempts`, `expires` |

`maq run` answers `prepare_group` without signaling. The daemon processes queued lifecycle events
and rechecks eligibility before authorizing the action with `control_group`. A prepare expires after
one tick interval, and so does an authorization: `expires` is one tick after it on the machine-wide
monotonic clock both processes read. The client applies a matching authorized action to its own group
before acknowledging it and prints `frozen` or `resumed` on success. It refuses an action it handles at
or after `expires` and answers `applied: false`. `exit_thawed` confirms that SIGCONT
released a stopped group for exit.

A matching `cliff_kill` authorizes SIGKILL through the same control exchange. A client
must advertise both capabilities to receive it. After applying the signal, the client
waits for the process group to exit. If SIGKILL ended the command, it sends a new
`request` on the same connection, or a waiting `redeclare` after a lost connection. A command
that already finished keeps its exit status. The retry preserves the original enqueue time and
sets `at_head: true` and `attempt: 2`. On the same connection, the daemon completes the prior
attempt and enqueues the retry before granting any other job against the released reservation.
When the attempt reaches `max_attempts`, the client reports `done` and exits 137 after the kill.

`argv`, `cwd` and status `command` carry valid UTF-8 as JSON strings and other byte strings as
`{"hex":"ff"}`. Text status quotes UTF-8 strings and formats byte strings with `b"\xff"` escapes.
Clients treat an unfamiliar waiting reason as a generic wait.

**Versions.** The daemon accepts its own version N (currently 2) and N−1 and returns the
negotiated version in `welcome`. Other versions get a refusal and the client exits 125
with `run maq service install`. Protocol 1 sessions receive only the original `memory` and
`head` wait reasons, `hex:` strings for non-UTF-8 status fields, and `orphan` for lingering jobs.
Restart recovery covers restart-capable clients from the first release onward.

**Orphan.** If the socket drops without `done` while the daemon runs, the job becomes an **Orphan**: it
keeps its reservation and remains measured while its process group has processes. If the direct
command exits and leaves other processes in its group, `maq run` returns the command's status and the
daemon shows the job as **lingering**. Neither state is requeued. The brake and cliff skip their
ownerless groups. A recorded freeze and reservation stay until the group is confirmed empty.

## 7. Restart without a state file

The daemon keeps no queue state on disk. When the socket drops, each `maq run` has 30 s to connect
and get its `redeclare` accepted. A freshly started daemon waits `restart_wait` (5 s) before any new
admission. Waiting jobs keep their place by `enqueued_at` and retain their recorded order when
timestamps tie. A live client thaws its group on disconnect and redeclares it with its resolved
memory request. The daemon measures restored jobs before granting against their reservations.
A restored group whose client never received a recorded start order remains measured and
reserved. Brake and cliff control require a known start order.

An empty advisory lock file serializes socket ownership and lets a replacement safely reclaim a
socket after an abrupt exit. Accepted gap: groups with no reconnecting owner run on unseen after
daemon restart. This includes Orphans and lingering groups whose owner was already gone or whose
direct command exits before the owner can reconnect.

## 8. Measurement (one tick per second)

Each tick reads:

- **nc/c**: non-compressed available pages over pages held by the compressor, from `host_statistics64`
  (the ratio behind macOS's own pressure thresholds: warning at < 1.0, pressure swap at < 0.67).
- **Pressure level**: `kern.memorystatus_vm_pressure_level` (1 normal, 2 warning, 4 critical).
- **Footprint per job**: `proc_listpids` filtered by each job's pgid, `proc_pid_rusage` →
  `ri_phys_footprint` summed (and `ri_user_time + ri_system_time` for `cpu_seconds`). Only queue jobs;
  no scan of other processes. A process running under another UID is unavailable to the daemon's
  counter reader. Status marks the job's footprint and CPU time unavailable, and admission waits for
  a readable sample or for the job to finish.
- **Cliff counters**: `vm.compressor.segment.total` / `.limit`,
  `vm.compressor_segment_pages_compressed` / `_limit`, `vm.swapusage`, free disk on `/System/Volumes/VM`.
  The daemon logs their deltas so the margin in seconds can be tuned later. If the log sink stalls,
  admission keeps running and the next report identifies the gap covered by its delta.

**Log** (stderr, the service's `daemon.log`; [#18](https://github.com/alvistar/maq/issues/18)). Each line
carries a UTC wall-clock time. A pressure and cliff snapshot at start and every `log_snapshot_interval`;
every tick while **armed** (pressure level not normal, nc/c under `gate_close_ratio`, a compressor ratio over
`log_arm_compressor_ratio`, a frozen job, or cliff near), preceded by an in-memory ring of the
`log_ring` before arming; a line at each gate change
and at each freeze, resume and cliff kill outcome (applied, refused, or unknown with its reason: the
authorization expired, the client disconnected, the job finished or its owner redeclared). A delta names
the span since the last written counters; `skipped N` counts only tick lines lost to a backed-up sink,
never lines left out on purpose, and `lost N notice(s)` counts notices past a 64-line backlog. A read failure is written when it starts or changes, and its
recovery writes a full baseline. Past `log_max_size` the writer copies the tail to `<log>.1` and truncates
the file in place: launchd opened it in append mode, so no reopen is needed.

([Admission parameters…](https://github.com/alvistar/guardrails/issues/17),
[cliff signal](https://github.com/alvistar/guardrails/issues/18))

## 9. Admission

- **Reservation** of a job = max(memory request, current footprint) while running; a frozen job keeps
  its reservation. A grant never takes the sum of reservations over the **memory budget**. A running
  job can grow past that budget after its grant. The daemon issues no further grants, including
  zero-byte requests, while measured reservations exceed the budget.
- **Memory budget**: `budget`, a share of physical RAM set by the profile (§12; `balanced`: 75 %, 36 GiB
  on 48 GiB); an absolute value overrides.
- **Pressure gate**: closes when the average of nc/c over `gate_close_window` is below `gate_close_ratio`
  (`balanced`: 5 s below 1.0), so a one-second dip from the kernel compressing pages does not stop the
  queue; reopens when nc/c > 1.25 for 10 s; always closed at
  pressure level 4.
- **Order.** Frozen jobs with a connected owner resume before any new admission. An ownerless group
  keeps its reservation. Then the head of the queue (oldest
  `enqueued_at`, `at_head` requests first) starts if its request fits. A later job may start before the
  head when its request fits, but only while the head has waited less than **T** (10 min); after T
  nothing starts until the head fits.

([Backend…](https://github.com/alvistar/guardrails/issues/11))

## 10. Brake

On queue jobs only. The daemon protects its oldest job in the running phase when it authorizes a
freeze. Orphan and lingering records keep their reservations outside that selection.
The owning client delivers the signal while it still holds the command's unreaped leader.
The condition can change after authorization while the action is crossing the socket.
The daemon selects groups by the order in which their starts were recorded. Without an owning
client the brake cannot establish group identity at delivery. It skips that group, keeps any
freeze reservation while the group lives and continues servicing connected jobs. A reconnecting
owner thaws its group before redeclaring it.

An authorized action waits one tick for the owning client to acknowledge it, and a pending freeze or
resume delays new grants for that time. If the client is paused with its socket open, the daemon then
closes that connection and treats the job as a lost client: an ownerless job that keeps its
reservation, with a freeze counted as possibly applied, outside brake and cliff selection. The brake,
the cliff and admission go on with the connected jobs. When the client resumes, it reads what was sent,
then the end of the connection; it thaws its group and redeclares it. A client paused between its
expiry check and its signal can still deliver the action late; the model `models/control.qnt` checks
that this keeps every reservation and the kill interval
([#7](https://github.com/alvistar/maq/issues/7)).

- **Freeze**: when the average of nc/c over `freeze_avg_window` is below `freeze_ratio` (profile
  `balanced`: 2 s below 0.67, where macOS starts pressure-driven swap), SIGSTOP the newest running job's process group. At
  least 20 s between two freezes. Repeat while the condition holds, until only the oldest runs. When the
  oldest runs alone, the brake does nothing.
- **Resume**: when nc/c > 1.25 for the job's calm time (10 s), SIGCONT the frozen job that started first; one at a
  time, at least 20 s between two resumes.
- **Last runner.** If no queue job is running, immediately resume the oldest frozen job that has an
  owning client. The calm time and resume interval apply again once a job is running.
- **Damping**: a job frozen again within 5 min of its resume doubles its calm time: 10, 20, 40, 80, at
  most 160 s. The counter resets after 5 min running without a freeze.

([Under memory pressure…](https://github.com/alvistar/guardrails/issues/9),
[Brake parameters…](https://github.com/alvistar/guardrails/issues/19))

## 11. Cliff

**Cliff near** when any of:

- a compressor ratio (segments or pages) ≥ 90 %;
- free swap + free disk on `/System/Volumes/VM` < 8 GiB;
- free swap < 256 MiB for more than 15 s with total swap not growing.

**Victim**, in order: the newest frozen job, then the newest running job. The oldest running job
with a live owner stays protected. Eligible victims have a connected owning client that supports
cliff control and an attempt within the configured limit. Ownerless groups keep their
reservations and remain measured while they live. With no eligible victim, the daemon logs that
pressure may come from outside the queue or from ownerless groups. The owning client receives
`cliff_kill` and delivers SIGKILL to its group.
At least 10 s before the next kill is considered. After an expired `cliff_kill` (§10), no other kill is
considered until its owner redeclares or its group is confirmed empty; that observation starts the 10 s
again, because the paused client may still deliver the old kill. The brake and admission go on meanwhile
(owner decision on [#7](https://github.com/alvistar/maq/issues/7)).
`proc_setpcontrol` is not used in v1.

## 12. Config

`~/Library/Application Support/maq/config.toml`; every key optional, its default in the binary; read at
daemon start (`maq service install` restarts it). Unknown keys and invalid values fail startup, naming
the line and column. Layers, highest first: `--profile`, the file, the profile's keys, the defaults
(confique).
Memory strings use integer `G` or `M` units. Durations use integer `s`, `m` or `h` units.

**Profiles.** `profile` names a set of thresholds; the default is `balanced`. A key written in the config
wins over its profile's value. The aim is to keep the Mac out of the red zone (pressure level 4, nc/c
< 0.52) while letting it work in the yellow one (level 2, nc/c < 1.0)
([#14](https://github.com/alvistar/maq/issues/14)):

| profile | `budget` | `gate_close_ratio` | `gate_close_window` | `freeze_ratio` | `freeze_avg_window` | effect |
|---|---|---|---|---|---|---|
| `cautious` | `"50%"` | 1.0 | `"1s"` | 1.0 | `"5s"` | freezes as soon as the Mac turns yellow |
| `balanced` | `"75%"` | 1.0 | `"5s"` | 0.67 | `"2s"` | freezes when pressure-driven swap starts |
| `packed` | `"90%"` | 0.8 | `"3s"` | 0.6 | `"1s"` | admits deeper into yellow, freezes just above red |

The budget grows with the profile because the pressure gate and the brake, not the budget, are what
keep the Mac out of red: at 50 % the queue stopped admitting with the Mac still green (nc/c about 6).
The gate averages for the same reason: with a 75 % or 90 % budget, one-second dips to 0.67 every 15 s or
so, with the Mac otherwise green, closed it on each dip and held the queue at 26 GiB.

`freeze_ratio` must be below `gate_open_ratio`, so a frozen job never resumes into a freeze.

| key | default |
|---|---|
| `profile` | `"balanced"` |
| `budget` | from the profile (or an absolute `"24G"`) |
| `default_request` | `"4G"` |
| `head_pass_limit` (T) | `"10m"` |
| `gate_close_ratio` | from the profile |
| `gate_close_window` | from the profile |
| `freeze_ratio` | from the profile |
| `gate_open_ratio` | `1.25` |
| `gate_open_calm` | `"10s"` |
| `tick` | `"1s"` |
| `restart_wait` | `"5s"` |
| `freeze_avg_window` | from the profile |
| `freeze_interval` | `"20s"` |
| `resume_interval` | `"20s"` |
| `damping_window` | `"5m"` |
| `damping_max_calm` | `"160s"` |
| `cliff_compressor_ratio` | `0.90` |
| `cliff_swap_disk_min` | `"8G"` |
| `cliff_stuck_swap_min` | `"256M"` |
| `cliff_stuck_swap_for` | `"15s"` |
| `cliff_kill_interval` | `"10s"` |
| `max_attempts` | `2` |
| `nice` | `0` |
| `log_file` | `"~/Library/Logs/maq/daemon.log"` (absolute or `~/`; read by `maq service install`) |
| `log_max_size` | `"20M"` (at least `"1M"`) |
| `log_ring` | `"30s"` (one tick to `"10m"`) |
| `log_snapshot_interval` | `"60s"` (at least one tick) |
| `log_arm_compressor_ratio` | `0.5` (in (0, 1]) |

## 13. The `q` client (in `alvistar/guardrails`)

`q [--mem N] -- <command>` calls `maq run`. The old form `q <group> -- <command>` ignores the group word,
prints a `maq:`-style warning on stderr and runs with the default request. `CI=true` and nesting run
directly. `skills/guardrails/recipes/queue.md` moves to the new form; it prescribes no tool-specific
flags (no JVM settings). Wiring `q-setup` to install maq is out of scope.

## 14. Release

Repo `alvistar/maq`, public, Rust (`libc` crate for `proc_pid_rusage`, `sysctlbyname`,
`host_statistics64`, `killpg`; `clap` for the command line, `confique` for `config.toml`). `versioning` convention: `VERSION` at the root, Keep a Changelog,
tag == VERSION gate. `dist` (cargo-dist) builds `aarch64-apple-darwin` and updates the formula in
`alvistar/homebrew-tap`; the formula has no `service` block.

## 15. Known unknowns (measure after v1 runs)

- Margin in seconds between "cliff near" and the kernel acting; whether 90 % is early enough.
- Whether gate and resume thresholds 1.25 / 10 s are right, and whether `balanced` and `packed` stay out
  of the red zone (nc/c falls from 1.0 to 0.67 in 1–2 s on a 48 GiB Mac:
  [#4](https://github.com/alvistar/maq/issues/4#issuecomment-7252669770)).
- Real cap on swap files on macOS 26.
