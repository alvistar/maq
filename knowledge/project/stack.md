---
type: Reference
title: stack
description: Languages, frameworks, key libraries, what is deliberately not used, and version constraints. Load when working with a specific technology.
tags:
- library
- package
- dependency
- technology
- version
sources: []
code_refs:
- Cargo.toml
- rust-toolchain.toml
last_updated: 2026-11-30
stale_after: 2027-05-28
---

# Stack

## Core Technologies

- **Rust** (`Cargo.toml`, toolchain pinned in `rust-toolchain.toml`) — one binary, no runtime; see [rust-for-the-daemon](/decisions/rust-for-the-daemon.md).
- **macOS on Apple Silicon only** (`aarch64-apple-darwin`) — maq reads Mach and `sysctl` memory counters that exist nowhere else; CI runs on a macOS runner for the same reason.

## Key Libraries

- **`libc`** — the only way maq reaches the kernel: `proc_pid_rusage` (footprint, CPU time), `proc_listpids` (processes of a pgid), `host_statistics64` (nc/c), `sysctlbyname` (pressure level, compressor, swap), `killpg`, `getpeereid`. No higher-level crate hides these calls.
- **`clap` and `confique`** — the command line and the `config.toml` layers; why, and the traps of each: [clap-and-confique-for-cli-and-config](/decisions/clap-and-confique-for-cli-and-config.md).
- **launchd** — runs the daemon as a user LaunchAgent that `maq service install` writes; see [user-launchagent-no-root](/decisions/user-launchagent-no-root.md).

## What We Deliberately Do NOT Use

- No pueue, membrake or other queue as a backend: [own-daemon-not-pueue-or-membrake](/decisions/own-daemon-not-pueue-or-membrake.md).
- No XPC or Mach services: a Unix socket with JSON lines, [unix-socket-not-xpc](/decisions/unix-socket-not-xpc.md).
- No state file: [no-state-file-clients-redeclare](/decisions/no-state-file-clients-redeclare.md).
- No `taskpolicy` clamp and no CPU rule in admission (`alvistar/guardrails` issue 21).
- No `service` block in the Homebrew formula: two plists would mean two daemons.

## Related

- [conventions](/project/conventions.md) — how a technology is used in this codebase
- [architecture](/architecture/architecture.md) — where a library sits in the flow
