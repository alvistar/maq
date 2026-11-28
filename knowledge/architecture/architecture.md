---
type: Reference
title: architecture
description: How the major pieces of this project connect and flow. Load when working on system design, integrations, or understanding how components interact.
tags:
- architecture
- system design
- integration
- flow
sources: []
code_refs:
- SPEC.md
- src/main.rs
last_updated: 2026-11-28
---

# Architecture

## System Overview

A caller runs `q --mem 6G -- cmd` (client in `alvistar/guardrails`) → `maq run` connects to the daemon's Unix socket and queues a memory request → the daemon grants it when the request fits the memory budget and the pressure gate is open → `maq run` starts the command itself in a new process group and reports the pgid → each 1 s tick the daemon reads nc/c, the pressure level, the footprint of each job's group and the cliff counters → under pressure it freezes the newest job; at the cliff it kills one and `maq run` requeues it at the head → `maq run` exits with the command's code. The full contract is `SPEC.md`.

## Key Components

- **`maq run`** — the client; owns the command (cwd, environment, TTY, signals) so the daemon never spawns anything. Requeues after a cliff kill.
- **daemon** (`maq daemon`) — the one queue per user: admission, brake, cliff, the tick. Keeps no state on disk.
- **`maq service`** — writes and loads the LaunchAgent plist.
- **`maq status`** — reads the queue for people and agents (`--json`).

## External Dependencies

- **XNU counters** — `host_statistics64`, `kern.memorystatus_vm_pressure_level`, `vm.compressor.*`, `vm.swapusage`, `proc_pid_rusage`; their meaning and thresholds were measured on macOS 26 (research in `alvistar/guardrails`, issues 4, 6, 18).
- **launchd** — keeps the daemon alive (`KeepAlive`).
- **Homebrew tap** `alvistar/homebrew-tap` — distribution, updated by `dist`.

## What Does NOT Exist Here

- No per-process-tree memory cap: macOS has none; maq only freezes and kills.
- No Linux support; CI and Linux developers run commands directly.
- No CPU limit in admission.
- `q` and its install by `q-setup` live in `alvistar/guardrails`.

## Related

- [stack](/project/stack.md) — when specific technology details are needed
- [state](/project/state.md) — for which of these components is working today
- [no-state-file-clients-redeclare](/decisions/no-state-file-clients-redeclare.md) — why a daemon restart is safe
