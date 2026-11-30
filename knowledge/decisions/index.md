# Decisions

One concept per decision. A decision is worth recording when it is non-obvious, when it constrains future work, or when knowing *why* prevents a mistake — not for every choice made.

## How to record one

Create `decisions/<slug>.md`. The slug is permanent: OKF ids are paths, and renaming one breaks every link to it, so choose a slug that names the decision, not its current title.

```markdown
---
type: Decision
title: Fixtures must be independently derived
description: Python fixtures are derived from the spec, never from Rust output, so parity is a test and not a tautology.
status: stable
date: 2026-09-04
tags:
- fixture
- parity
sources:
- resource: ../../docs/plans/2026-09-04-001-fixtures-plan.md
code_refs:
- core/fixtures/
last_updated: 2026-09-16
---

# Fixtures must be independently derived

## Context and Problem Statement
## Considered Options
- <option> — why it lost, in one line
## Decision Outcome
Chosen option: <option>, because <the reason that decided it>.
### Consequences
### Confirmation

## Related
- [stack](/project/stack.md) — the parity this decision protects
```

The body follows [MADR](https://adr.github.io/madr/)'s minimal template, adapted: each considered option carries the reason it lost on its own line, `## Related` replaces More Information, and the frontmatter is OKF's. `### Confirmation` is optional: write it only to name the invariant the decision protects and the check or test that enforces it, never to restate that check; otherwise leave the heading out, since the gate rejects an empty section. Decisions written in the earlier Context / Decision / Reasoning shape stay as they are.

Rules the gate enforces:

- `status` uses OKF's own vocabulary, which `okf validate --strict` enforces: `stable` for a decision in force, `deprecated` for one superseded (`draft` while it is still being discussed). `date` and `last_updated` are ISO dates.
- Every decision links to at least one concept **outside** `decisions/` — a decision that only points at other decisions is an island `okf validate` cannot see.
- A superseded decision is never deleted: set `status: deprecated` and `superseded_by: /decisions/<new-slug>.md`, add a `Superseded by` line under `## Related` that links the same file, and have the new decision link back. Deprecated decisions take no `stale_after`. `superseded_by` appears on a deprecated concept only.
- A `sources` item that names a repository file is written relative to the decision, as a link is: `../../docs/plans/x.md` from `decisions/`. OKF v0.3 resolves a path without a leading `/` from the file's folder, so `docs/plans/x.md` would name `decisions/docs/plans/x.md`. A source the checkout lacks (a submodule, a private note) is a warning, never a failure.
- Add a row below with the description verbatim.

## Index
- [own-daemon-not-pueue-or-membrake](/decisions/own-daemon-not-pueue-or-membrake.md) — maq is a new daemon: pueue counts slots not memory, and membrake admits by learned peak and brakes jobs outside its queue.
- [rust-for-the-daemon](/decisions/rust-for-the-daemon.md) — maq is written in Rust because libc reaches proc_pid_rusage, sysctlbyname and killpg directly, in one binary with no runtime.
- [user-launchagent-no-root](/decisions/user-launchagent-no-root.md) — maq runs as a user LaunchAgent with a 0600 socket: freezing and measuring the user's own jobs needs no root.
- [unix-socket-not-xpc](/decisions/unix-socket-not-xpc.md) — maq run and the daemon talk newline-delimited JSON over a Unix socket; XPC was rejected for thin Rust bindings and hard debugging.
- [no-state-file-clients-redeclare](/decisions/no-state-file-clients-redeclare.md) — Clients restore connected jobs after a daemon restart; maq keeps no queue state on disk.
- [Keep the caller's controlling terminal](/decisions/caller-terminal-foreground.md) — A foreground job receives the caller's real terminal and keyboard signals directly.
- [The Homebrew tap advances with stable releases](/decisions/homebrew-tap-advances.md) — A delayed release retry preserves the newest stable formula, and replaying a completed publication verifies what is already there.
- [Let the owning client signal its process group](/decisions/client-signals-owned-group.md) — The daemon selects a job and the owning client keeps the group leader unreaped through signal delivery.
- [Expire an unacknowledged authorization and drop its client](/decisions/authorization-expires-and-drops-the-client.md) — A brake or cliff authorization lasts one tick; without an acknowledgement the daemon drops that client as lost, and an expired kill holds the cliff until its group is settled.
- [Brake profiles aim at the red zone, not the yellow one](/decisions/brake-profiles-aim-at-the-red-zone.md) — The brake has a threshold of its own, apart from the pressure gate, and named profiles set both with the memory budget; the default, balanced, freezes when pressure-driven swap starts, so the Mac may work in yellow but should stay out of red.
- [The daemon logs to one file, written less and capped in place](/decisions/daemon-log-file-capped-in-place.md) — Under the LaunchAgent the daemon's stderr is one log file (log_file, by default ~/Library/Logs/maq/daemon.log); the daemon writes every tick only while armed and truncates the file in place past a cap, with no rename rotation, no os_log and no logging crate.
- [clap parses the command line and confique layers config.toml](/decisions/clap-and-confique-for-cli-and-config.md) — The hand-written parser and the TOML-table profile merge gave way to clap derive and confique layers, so new options and keys (the log settings first) get help, defaults and precedence from one place; unknown keys still fail startup.
