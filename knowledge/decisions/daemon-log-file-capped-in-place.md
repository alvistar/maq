---
type: Decision
title: The daemon logs to one file, written less and capped in place
description: Under the LaunchAgent the daemon's stderr is one log file (log_file, by default ~/Library/Logs/maq/daemon.log); the daemon writes every tick only while armed and truncates the file in place past a cap, with no rename rotation, no os_log and no logging crate.
status: stable
date: 2026-11-29
tags:
- log
- launchd
- diagnostics
- cliff tuning
sources: []
code_refs:
- src/log.rs
- src/daemon.rs
- src/service.rs
last_updated: 2026-11-30
stale_after: 2027-05-30
---

# The daemon logs to one file, written less and capped in place

## Context and Problem Statement
`SPEC.md` §8 and §11 promise a log of pressure, cliff counters and "no eligible victim" so the cliff margin can be tuned. The first plist set no `StandardErrorPath`, so launchd sent all of it, startup config errors included, to `/dev/null` ([#18](https://github.com/alvistar/maq/issues/18)). A line per tick is about 46 MB a day, so a plain file would fill the disk.
## Considered Options
- Rename-based rotation by the daemon — launchd opens the file once; after a rename the daemon keeps writing to the old inode (verified on Darwin 25.6), so it needs a reopen of fd 2 or a restart.
- The unified log (`os_log`) — needs FFI or a crate, and third-party messages persist only until storage pressure evicts them.
- A logging crate (`flexi_logger`, `tracing` + `file-rotate`) — no bounded, lossy mode off the queue owner's thread, rotation switches files, and buffered modes lose lines on `process::exit`; it would save about 35 lines for 6 to 11 crates (owner, 2026-11-30, on the issue).
- One file, a log policy that writes less, and a hard cap by truncating in place.
## Decision Outcome
Chosen option: one file, written less and capped in place (owner, 2026-11-29), because launchd opens `StandardErrorPath` in append mode, so after `ftruncate` the next write lands at offset 0 with no hole and no reopen, and the startup error that `main` writes before any thread starts reaches the same file.
### Consequences
- Logging less is not a bound by itself: swap and disk counters move on most ticks of a busy Mac, and a broken config adds lines on every launchd respawn. The cap is what bounds the file; the policy keeps the useful seconds inside it.
- 1 Hz data matters only near strain, so the full tick lines are written while the log is armed, plus the in-memory ring of ticks before arming. The arming signs live in `armed` in `src/daemon.rs`.
- The diagnostics thread stays behind a bounded channel with `try_send`; a lost line is counted as `skipped`, a line left out on purpose never is, and each delta names its span.
- A changed plist needs `bootout` then `bootstrap`: `kickstart -k` restarts the definition launchd already holds (verified). After `bootout` nothing is loaded and `KeepAlive` cannot help, so `install` retries `bootstrap` and fails loudly.
- The cap truncates only when fd 2 is the file at the service's log path (same device and inode), so a terminal or a redirect is never truncated.
- The path and the policy's sizes are `log_*` config keys (owner, 2026-11-30). launchd opens the path the plist names, so `install` resolves it once (`--log`, then `log_file`) and writes it twice: as `StandardErrorPath` and as the daemon's `--log`, the path the cap compares fd 2 against. A `log_file` edited later changes nothing until the next `install`.
- maq deletes a log only on a yes at the terminal or with `--purge`: a log is most wanted right after something went wrong, which is when someone reinstalls or uninstalls.

## Related
- [state](/project/state.md) — the working line this decision backs
- [user-launchagent-no-root](/decisions/user-launchagent-no-root.md) — the LaunchAgent whose plist carries the log path
