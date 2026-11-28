---
type: Decision
title: "No state file: clients re-declare their jobs"
description: "A daemon restart forgets nothing because each maq run reconnects and re-declares its job; maq keeps no state on disk."
status: stable
date: 2026-11-28
tags:
- restart
- state
- recovery
- daemon
sources: []
code_refs: []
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
Chosen option: each `maq run` reconnects and sends `redeclare` (pgid, request, enqueue time); a fresh daemon waits 5 s before new admissions. Accepted gap: a command whose `maq run` died with SIGKILL during the restart runs unseen.
### Consequences
The protocol must stay readable one version back (N−1).
## Related
- [architecture](/architecture/architecture.md) — the daemon that keeps no state
- [unix-socket-not-xpc](/decisions/unix-socket-not-xpc.md) — the protocol that carries redeclare
