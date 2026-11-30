---
type: Reference
title: state-evidence
description: The evidence behind each line of state.md — dates, PRs, measurements, what was observed where, and what is still owed. Load when one state line matters to the task; never read it whole at session start.
tags:
- state
- evidence
- what is owed
sources: []
code_refs: []
last_updated: 2026-11-30
stale_after: 2027-02-28
---

# Project state — the evidence

**Working:**
- 2026-11-28: the native tests in `tests/run_daemon.rs` exercised SIGKILL recovery, competing starts, waiting order and retained reservations, protocol compatibility, and a service dry run. The checked-in configuration table exercises the binary defaults.
- 2026-11-28: the native tests in `tests/run_daemon.rs` exercised the binary through a temporary socket, including contention, status, and signal delivery. Admission at the head limit was exercised with an injected time in `src/queue.rs`.
- 2026-11-28: an injected clock and readings exercised admission through pressure and footprint changes. The [counter playbook](/playbooks/read-macos-memory-counters.md) records the Apple Silicon `vm_stat` comparison. Cliff readings are evidence for tuning.
- 2026-11-28: a fake clock and readings exercised the brake's ordering, damping and reservations. A native process test stopped and continued a command and observed its exit after TERM. On 2026-11-29 the [real-pressure load run](/playbooks/load-test-the-brake.md) on the owner's 48 GiB work Mac froze the newest queue job twice, never `oldest`, and froze no process started outside the queue ([results](https://github.com/alvistar/maq/issues/4#issuecomment-7252669770)). The resume order under real pressure was not watched: it needs sustained swap.
- 2026-11-28: fake readings and clock exercised cliff thresholds, victim selection, and spacing. An isolated socket drove a native process group through two attempts and verified requeue and exit 137. The real cliff margin remains unmeasured.
- 2026-11-30 ([#18](https://github.com/alvistar/maq/issues/18)): unit tests in `src/daemon.rs` exercise the arming rule, the 30-tick ring dump, the minute snapshot, a backed-up sink and a lasting read failure; `src/log.rs` tests the timestamp and the in-place truncation; `src/service.rs` tests the reload with a fake launchctl; the dry run in `tests/run_daemon.rs` checks the plist keys and the log directory. On 2026-11-30 the path and the policy became `log_*` keys: `src/config.rs` tests the defaults and the bounds, `src/daemon.rs` a ring and snapshot set from config, `src/service.rs` the plist's two log entries and the delete-on-yes rules with a fake launchctl and confirm, and `tests/run_daemon.rs` the `--log` over `log_file` precedence. On 2026-11-30, with the 0.2.0 release build linked at `/opt/homebrew/bin/maq` on macOS 26 (no other maq installed): `maq service install` loaded the agent, `launchctl print` showed `daemon --log` and the stderr path, and the log got stamped lines; `install --log ~/Library/Logs/maq-test/other.log` on the loaded agent changed the pid and the stderr path, and with no terminal kept the old log with its message; `uninstall --purge` unloaded it (print 113) and deleted the log. Owed: the cap on the real file under launchd, and the volume on a real idle Mac.
- 2026-11-29: `models/check.sh` ran tla-mc on `models/control.qnt` (3 jobs, time as capped ages, so every run length): `safe` holds over 1,289,565 distinct states, and each rule turned off gives its counterexample. Fake-clock queue tests drop a paused client after one tick and hold the cliff after an expired kill; a client test refuses an expired action. A real paused `maq run` under real pressure was not driven. [Issue #7](https://github.com/alvistar/maq/issues/7)
- 2026-11-29: tag `v0.1.0` ran the release workflow green on every job (run 46248324673): the GitHub release holds `maq-aarch64-apple-darwin.tar.xz`, its checksum and `maq.rb`, and the job committed `Formula/maq.rb` to `alvistar/homebrew-tap`. TLC agreed with tla-mc on every row of `models/control.qnt` before the tag. `brew install alvistar/tap/maq` was not run on a clean Mac. The workflow patch is in [regenerate-release-workflow](/playbooks/regenerate-release-workflow.md). The README and `docs/` examples were run against a private daemon (isolated `HOME` and `MAQ_SOCKET`) on the same day. 2026-11-30: tag `v0.2.0` ran the same workflow green (run 46391162527), and the tap's `maq.rb` moved to 0.2.0.

**Not yet built:**
- The remaining v1 work is specified in `SPEC.md` from the wayfinder map in `alvistar/guardrails` (issue 3, closed tickets 7–21): the `q` client's new form, which waits on the release.
- Unmeasured numbers to tune after v1 runs: the cliff margin in seconds, whether 90 % compressor ratio is early enough, the 1.25 / 10 s gate and resume values, whether the `balanced` and `packed` profiles stay out of the red zone on other Macs and real builds (one run each on 2026-11-29 never went below nc/c 0.64: [profiles](https://github.com/alvistar/maq/issues/14), [cliff signal](https://github.com/alvistar/guardrails/issues/18), [brake parameters](https://github.com/alvistar/guardrails/issues/19)).

**Known issues:**
- None known.

## Related

- [state](/project/state.md) — the one-line snapshot this file backs
