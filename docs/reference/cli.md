# CLI reference

`maq` has four commands. Any other first argument, `--help` included, prints
`maq: usage: maq <run|status|service|daemon>` and exits 125. [`SPEC.md`](../../SPEC.md) §3–§6 is
the contract behind this page.

## `maq run [--mem <n>G|<n>M] -- <command> [args…]`

Waits in the queue for a grant, then runs the command in a new process group with the caller's
working directory, environment, TTY, stdout and stderr. It exits with the command's exit code.

| Argument | Meaning |
|---|---|
| `--mem <n>G` / `--mem <n>M` | The memory request, in GiB or MiB: an integer and a required unit (`6G`, `512M`). It must come before `--`. Without it, the daemon uses `default_request` (4 GiB) and `maq run` prints `maq: no --mem specified, requesting 4G`. |
| `--` | Required. Everything after it is the command and its arguments. |

**Daemon down.** `maq run` tries the socket for 30 s, then exits 125 with
`maq: daemon did not respond, run maq service install`. It never runs a command without a grant.

### Environment

| Variable | Effect |
|---|---|
| `MAQ_JOB` | Set by `maq run` in the command's environment to the job id. A `maq run` that finds it set runs its command directly, without the daemon. |
| `CI=true` | `maq run` runs the command directly, without the daemon. |
| `MAQ_SOCKET` | Path of the daemon's socket, for every command. Default `~/Library/Application Support/maq/maq.sock`. Used by the tests to run a private daemon. |

### Exit codes

| Code | Meaning |
|---|---|
| the command's own | The command ended normally. |
| 125 | maq could not start the command: daemon down for 30 s, invalid `--mem`, protocol version refused, or a usage error. |
| 126 / 127 | The command is not executable / not found. |
| 128+n | The command died of signal n, or `maq run` left the queue on signal n while waiting. |
| 137 | The command was killed at the cliff `max_attempts` times (2 by default). |

A clash with the command's own codes is accepted: every line maq writes on stderr starts with
`maq:`.

### Lines on stderr

One line at each change of state:

| Line | When |
|---|---|
| `maq: waiting for memory: need 4G, 2G free in budget` | The request does not fit the free part of the memory budget. |
| `maq: waiting for the pressure gate` | macOS is under memory pressure. |
| `maq: waiting for the brake` | A freeze or resume is in progress. |
| `maq: waiting behind the head` | The oldest waiting job has waited past `head_pass_limit` (10 min), so nothing else starts until it fits. |
| `maq: waiting for job measurements` | The daemon could not read a job's footprint and waits for a readable sample. |
| `maq: waiting for daemon restart recovery` | The daemon just started and gives running jobs `restart_wait` (5 s) to reconnect. |
| `maq: still waiting: 60s elapsed, position 1` | Every 60 s while the job waits. |
| `maq: granted` | The job starts. |
| `maq: frozen` / `maq: resumed` | The brake stopped (SIGSTOP) or continued (SIGCONT) the command's group. |
| `maq: still frozen: 60s elapsed, position 1` | Every 60 s while the job is frozen. |
| `maq: killed at the cliff` | The cliff killed the command's group. `maq run` queues it again at the head. |
| `maq: requeued at the head` | The retry after a cliff kill is in the queue. |
| `maq: killed at the cliff 2 times, not retrying` | Last line before exit 137. |
| `maq: peak 9G > request 6G` | At the end, when the command used more than its request. |

While the command runs normally, maq prints nothing.

### Signals

| State | INT, TERM or HUP |
|---|---|
| waiting | `maq run` leaves the queue and exits 128+n. |
| running | Forwarded to the command's process group; `maq run` exits with the command's code. A second signal sends SIGKILL to the group. |
| frozen | Forwarded, then SIGCONT so the command can handle it. |

When the caller owns the terminal's foreground, the command's group gets it while it runs, so
Ctrl-C reaches the command directly. Ctrl-Z is not supported: it stops the command while the job keeps
its reservation.

## `maq status [--json]`

Lists the queue in display order.

```
ID	STATE	REQUEST	RESERVATION	FOOTPRINT	WAIT (MS)	ATTEMPT	CWD	COMMAND
2	running	6G	6G	999640B	0	1	"/Users/you/src"	["sleep", "30"]
3	waiting	4G	0G	-	3008	1	"/Users/you/src"	["sh", "-c", "echo hello"]
```

| Column / JSON field | Meaning |
|---|---|
| `ID` / `id` | Job id, the value of `MAQ_JOB`. |
| `STATE` / `state` | `waiting`, `running`, `frozen`, `orphan` (its `maq run` went away without reporting the end; it keeps its reservation while its processes live), or `lingering` (the command ended and left processes in its group). |
| `REQUEST` / `request` | The memory request. JSON: bytes. |
| `RESERVATION` / `reservation` | What the job holds in the budget: the request or the footprint, whichever is larger. JSON: bytes. |
| `FOOTPRINT` / `footprint` | The process group's current physical footprint (Activity Monitor's Memory column). `-` / `null` when unavailable. |
| `WAIT (MS)` / `wait_time` | Milliseconds the job waited before its grant. |
| `ATTEMPT` / `attempt` | 1, or 2 after a cliff kill. |
| `CWD` / `cwd`, `COMMAND` / `command` | Where and what it runs. Non-UTF-8 bytes appear as `{"hex": "…"}` in JSON. |
| `cpu_seconds` (JSON only) | User plus system time of the process group. |

`maq status` does not retry: with no daemon it fails at once, for example with
`maq: No such file or directory (os error 2)`, and exits 125.

## `maq service install | uninstall`

`install` writes `~/Library/LaunchAgents/maq.plist` (label `maq`, `RunAtLoad`, `KeepAlive`, program
`/opt/homebrew/bin/maq daemon`) and loads it, or restarts the daemon when it is already loaded.
Run it again after `brew upgrade maq` and after each change to `config.toml`. It is safe with jobs
running. `uninstall` unloads the agent and removes the plist. Both refuse to run as root.

The plist starts `/opt/homebrew/bin/maq`, the Homebrew path. A `maq` installed elsewhere needs its
own LaunchAgent.

## `maq daemon [--profile cautious|balanced|packed]`

The daemon itself. The service runs it; run it by hand only to test or to read its log. It reads
`~/Library/Application Support/maq/config.toml` at start and refuses to start, with exit 125, on an
unknown key, an invalid value or an unknown profile. `--profile` wins over the config's `profile`
key ([configuration reference](config.md)).

The daemon writes its log on stderr, one `maq: pressure nc/c=… level=…` line and one
`maq: cliff counters=…` line per tick. The LaunchAgent sets no log file, so under the service this
log is discarded. To read it, run `maq service uninstall`, then `maq daemon` in a terminal.
