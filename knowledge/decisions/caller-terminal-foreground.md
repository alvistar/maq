---
type: Decision
title: Keep the caller's controlling terminal
description: A foreground job receives the caller's real terminal and keyboard signals directly.
status: stable
date: 2026-11-28
tags:
- terminal
- signals
- process groups
sources: []
code_refs:
- SPEC.md
- src/client.rs
- src/ffi.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
---

# Keep the caller's controlling terminal

## Context and Problem Statement

The job needs its own process group for signal forwarding and the caller's
controlling terminal for interactive reads. Darwin sends terminal-generated
interrupts to the foreground process group.

## Considered Options

- A PTY relay would let maq count keyboard interrupts at the cost of changing the
  terminal the command sees and taking over its I/O.

## Decision Outcome

The owner chose foreground handoff in issue #2 to preserve the caller's actual
TTY and inherited streams. Keyboard Ctrl-C follows terminal job control.
Escalation covers repeated signals addressed to maq itself.

### Confirmation

The native integration test exercises an interactive read through a real TTY
and separately checks escalation for signals addressed to the client.

## Related

- [conventions](/project/conventions.md) — where the client and daemon divide lifecycle responsibilities
