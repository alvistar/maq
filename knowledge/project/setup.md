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

For development on 2026-11-28, an isolated daemon and its client can share a
short `MAQ_SOCKET` in a private temporary directory. For example, run
`scratch=$(mktemp -d /tmp/maq-dev.XXXXXX)`, then
`HOME="$scratch" MAQ_SOCKET="$scratch/maq.sock" cargo run -- daemon`. In another
terminal, reuse that socket with `cargo run -- status --json`. A short path fits
Darwin's socket address. INT or TERM removes the socket. Leave the adjacent
lock file alone while any daemon could be using it.

To exercise service installation in a temporary directory, set `HOME` to that
directory and `MAQ_SERVICE_DRY_RUN=1`. A temporary HOME alone still uses the
current user's launchd domain.

Run the integration tests with `cargo test --test run_daemon`. The tests start
their own daemons and sockets beside any installed instance.

## Environment Variables

- `MAQ_JOB` (set by maq) — marks a command already inside a queue job; a nested `maq run` runs directly.
- `CI` (optional) — `true` makes `maq run` run the command directly.

## Common Issues

None recorded yet.

## Related

- [stack](/project/stack.md) — the versions the prerequisites pin
