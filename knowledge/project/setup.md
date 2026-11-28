---
type: Reference
title: setup
description: Prerequisites, first-time setup, environment variables, and the issues that actually occur. Load when setting up the project or when the environment misbehaves.
tags:
- setup
- install
- environment
- getting started
- local development
sources: []
code_refs:
- mise.toml
- src/cli.rs
- src/daemon.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Setup

## Prerequisites

- macOS on Apple Silicon.
- rustup: the toolchain in `rust-toolchain.toml` installs on first `cargo` call.
- mise: installs prek, cargo-deny, cargo-machete and osv-scanner from `mise.toml`.

## First-time Setup

1. `mise install`
2. `mise exec -- prek install` (the hook lives in the git common dir, so every worktree gets it)
3. The check command in CLAUDE.md.

For development, set `MAQ_SOCKET` to a socket path in a private temporary
directory before starting the daemon. Use the same value for the client. Pick a
short path to fit Darwin's Unix socket address and shut down the daemon with
INT or TERM so it removes the socket.

Run the integration tests with `cargo test --test run_daemon`. The tests start
their own daemons and sockets beside any installed instance.

## Environment Variables

- `MAQ_JOB` (set by maq) — marks a command already inside a queue job; a nested `maq run` runs directly.
- `CI` (optional) — `true` makes `maq run` run the command directly.

## Common Issues

None recorded yet.

## Related

- [stack](/project/stack.md) — the versions the prerequisites pin
