---
type: Decision
title: Let the owning client signal its process group
description: The daemon selects a job and the owning client keeps the group leader unreaped through signal delivery.
status: stable
date: 2026-11-28
tags:
- brake
- process groups
- signals
sources: []
code_refs:
- src/client.rs
- src/daemon.rs
- src/ffi.rs
- src/protocol.rs
- src/queue.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
---

# Let the owning client signal its process group

## Context and Problem Statement

A process group number can be reused after the group disappears. A daemon that
looks up a number and then signals it cannot keep those operations tied to the
same group.

## Considered Options

- Probe the numeric group before using it. A group can disappear and its number
  can be reused after the probe.
- Have the parent signal its group before it reaps the leader. The leader's PID
  stays reserved through delivery.

## Decision Outcome

The Queue rechecks eligibility after the owning client confirms readiness.
Authorization is the point at which pressure and the oldest running job are
evaluated. An older job can stop running before the authorized signal is
delivered. If that leaves no runner, the Queue restores the oldest frozen job
with an owner without waiting for calm. The client
holds the group leader unreaped during the call, and declines new control
once it starts forwarding an exit signal. Use the same control path when
adding actions that signal the job group. A client advertises cliff support
separately so an older brake-capable client can keep running. A cliff retry
waits for the rest of the group to exit while the client still holds the
leader's identity. The queue finishes the prior attempt and puts its retry at
the head in one owner turn so a waiting job cannot take the released
reservation in between. Uncertain group exit keeps the old reservation with
the orphan and prevents a second command from starting.

Without a participating client, keep measuring the group and keeping its reservation.
Cliff selection and its oldest-runner protection consider groups with a live owner.
Connected jobs continue. Losing an owner
after authorization can leave an unresolved freeze until the group is gone or
restart reconciliation recovers its owner.

The owner accepted a remaining gap for the integration PR on 2026-11-28. A
paused client can keep its socket open after authorization, so disconnect
reconciliation cannot help. A daemon-side timeout alone would let the
resumed client apply an old authorization. Resolve the delivery contract
before the first release. [Issue #7](https://github.com/alvistar/maq/issues/7)

### Confirmation

The fake-clock tests check acknowledged state changes from the Queue. The
isolated process test verifies that an actual stop, resume and exit reach the
owned group. Darwin can report a stopped child through the exit probe, so the
client distinguishes exit dispositions before it calls the reaping wait.

## Related

- [load-test-the-brake](/playbooks/load-test-the-brake.md)
