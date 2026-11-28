---
type: Decision
title: "No state file: clients re-declare their jobs"
description: "Clients restore connected jobs after a daemon restart; maq keeps no queue state on disk."
status: stable
date: 2026-11-28
tags:
- restart
- state
- recovery
- daemon
sources: []
code_refs:
- src/daemon.rs
- src/client.rs
- src/queue.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# No state file: clients re-declare their jobs

## Context and Problem Statement
In the membrake trial a restart forgot running admissions. maq must survive `brew upgrade && maq service install` with jobs running.
## Considered Options
- A state file — can disagree with the processes that actually run, and needs recovery rules.
- Clients re-declare.
## Decision Outcome
A fresh daemon leaves time for clients to reconstruct its queue and
reservations. Any group whose owner cannot reconnect can run unseen after a
restart. This includes lingering groups whose direct command exits before it
reconnects. Keep the ordering information with the client so reconnect order
cannot move waiters or change which running job the brake protects.
The empty socket lock file gives competing starts a shared inode and survives a
crash without retaining ownership. Removing it while a daemon is active would
let a second daemon acquire a different inode and displace the first.
### Consequences
The protocol must stay readable one version back (N−1).
## Related
- [architecture](/architecture/architecture.md) — the daemon that keeps no state
- [unix-socket-not-xpc](/decisions/unix-socket-not-xpc.md) — the protocol that carries redeclare
