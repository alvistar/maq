---
type: Decision
title: Expire an unacknowledged authorization and drop its client
description: A brake or cliff authorization lasts one tick; without an acknowledgement the daemon drops that client as lost, and an expired kill holds the cliff until its group is settled.
status: stable
date: 2026-11-29
tags:
- brake
- cliff
- protocol
- model
sources:
- resource: https://github.com/alvistar/maq/issues/7
code_refs:
- models/control.qnt
- models/check.sh
- src/queue.rs
- src/client.rs
- src/daemon.rs
- src/protocol.rs
- src/ffi.rs
last_updated: 2026-11-29
---

# Expire an unacknowledged authorization and drop its client

## Context and Problem Statement

The daemon authorizes one freeze, resume or cliff kill at a time and waits for the owning
`maq run` to acknowledge it. A `maq run` that is stopped itself, with its socket open, stopped every
other brake and cliff action and, for a freeze or resume, every grant. The client delivers the
signal, so the daemon can never know for sure whether a late signal still lands.

## Considered Options

- Keep waiting, as a documented limit. One paused client can stall the queue up to the cliff, with
  no bound.
- Expire the authorization and keep the connection, counting the action as uncertain. It needs a new
  state and rules for late acknowledgements on a live connection.
- Expire the authorization and drop the connection. It reuses the lost-client path (#6) that the
  owner already approved.
- After an expired kill, let the cliff go on after its interval. The model shows a late kill then
  lands inside the next interval.

## Decision Outcome

Chosen option: expire after one tick and drop the connection, and hold the cliff after an expired
kill (owner, 2026-11-29). The authorization carries its deadline on the machine-wide monotonic clock
both processes read (`ffi::shared_clock`), and the client checks it right before the signal.

### Consequences

- A paused client's job becomes ownerless with its reservation; a freeze counts as possibly applied.
- While a kill is held, only the cliff waits: the brake and admission go on.
- A client paused between its check and its signal can still signal late. The model finds that
  trace (`noLateSignal`); the hold and the kept reservation make it harmless for the properties
  checked. The client's check is defence in depth: `safe` holds without it.
- Tests freeze the shared clock at zero, so an in-process daemon and client agree on it.

### Confirmation

`models/check.sh` turns each rule off and expects its counterexample back: without the expiry one
paused client stalls the others, without the hold two kills land inside one interval. The queue
tests named `an_expired_*` and `an_unacknowledged_*` and the client test
`an_action_read_after_its_expiry_is_refused_without_a_signal` fail when the code they cover is
removed.

## Related

- [Let the owning client signal its process group](/decisions/client-signals-owned-group.md) — why
  the daemon cannot deliver the signal itself
- [state](/project/state.md) — the brake and cliff lines this changes
