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

[TO BE DETERMINED — populate after first implementation]: how to run a development daemon on its own socket beside an installed one.

## Environment Variables

- `MAQ_JOB` (set by maq) — marks a command already inside a queue job; a nested `maq run` runs directly.
- `CI` (optional) — `true` makes `maq run` run the command directly.

## Common Issues

None recorded yet.

## Related

- [stack](/project/stack.md) — the versions the prerequisites pin
