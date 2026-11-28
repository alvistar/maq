---
type: Decision
title: "Unix socket with JSON lines, not XPC"
description: "maq run and the daemon talk newline-delimited JSON over a Unix socket; XPC was rejected for thin Rust bindings and hard debugging."
status: stable
date: 2026-11-28
tags:
- protocol
- socket
- xpc
- json
sources: []
code_refs: []
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Unix socket with JSON lines, not XPC

## Context and Problem Statement
`maq run` and the daemon need a local, per-user channel with versioned messages.
## Considered Options
- XPC / launchd Mach services — thin Rust bindings, no `nc -U`/`socat` debugging, no test without launchd; on-demand activation is not needed (KeepAlive plus a 30 s client retry).
- Unix socket, newline-delimited JSON.
## Decision Outcome
Chosen option: Unix socket with JSON lines, protocol version in `hello`, the daemon accepting N and N−1. Message list in `SPEC.md` section 6; grilled in [Wire protocol](https://github.com/alvistar/guardrails/issues/20).
## Related
- [architecture](/architecture/architecture.md) — the two ends of the socket
