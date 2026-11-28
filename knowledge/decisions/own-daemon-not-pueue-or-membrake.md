---
type: Decision
title: "Our own daemon, not pueue or membrake"
description: "maq is a new daemon: pueue counts slots not memory, and membrake admits by learned peak and brakes jobs outside its queue."
status: stable
date: 2026-11-28
tags:
- backend
- pueue
- membrake
- queue
sources: []
code_refs: []
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Our own daemon, not pueue or membrake

## Context and Problem Statement
Admission must reserve each job's declared memory request in a fixed memory budget and brake only the queue's own jobs. Something has to carry that logic.
## Considered Options
- pueue with a governor rewriting the slot count — slots per group and no memory check; the request and the brake would live outside it anyway.
- membrake, adapted upstream or forked — its wire message carries no declared memory, its brake targets outside processes first and fires after swap, a restart forgets admissions; adapting it rewrites nearly all of its policy.
- Our own daemon.
## Decision Outcome
Chosen option: our own daemon, because every other option needs the same new policy plus a fight with code built for another model. We copy rules, not code: membrake's bounded passing of the head and cliff kill, Buck2's brake (freeze newest, never oldest).
### Consequences
One machine-wide queue, no groups or slots. Grilled in [Backend for dynamic slots](https://github.com/alvistar/guardrails/issues/11).
## Related
- [architecture](/architecture/architecture.md) — the daemon this decision created
- [stack](/project/stack.md) — what the daemon does not use
