---
type: Decision
title: "Rust for the daemon"
description: "maq is written in Rust because libc reaches proc_pid_rusage, sysctlbyname and killpg directly, in one binary with no runtime."
status: stable
date: 2026-11-28
tags:
- rust
- language
- libc
sources: []
code_refs: []
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Rust for the daemon

## Context and Problem Statement
The daemon calls `proc_pid_rusage`, `host_statistics64`, `sysctlbyname` and `killpg` every second and ships as one Homebrew binary.
## Considered Options
- Go — needs cgo or purego for `proc_pid_rusage`.
- Rust.
## Decision Outcome
Chosen option: Rust, because the `libc` crate exposes every call directly and the result is one static binary. Grilled in [Daemon: repo, language, and how q-setup installs it](https://github.com/alvistar/guardrails/issues/16).
## Related
- [stack](/project/stack.md) — the toolchain and the one library
