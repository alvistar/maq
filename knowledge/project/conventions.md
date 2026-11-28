---
type: Reference
title: conventions
description: How code is written in this project — naming, structure, patterns, and the checks most likely to catch a mistake here. Load when writing or reviewing code.
tags:
- convention
- naming
- style
- structure
- checklist
sources: []
code_refs:
- .pre-commit-config.yaml
- Cargo.toml
- src/daemon.rs
- src/queue.rs
- src/ffi.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
---

# Conventions

## Naming

- Glossary terms in code and docs exactly as in `GLOSSARY.md`: grant, memory request, reservation, memory budget, pressure gate, brake, cliff, orphan. Never slot, group, lease or governor.
- Every line maq prints on stderr starts with `maq:`; it is how a caller tells maq's lines from the command's.

## Structure

The daemon event loop owns the Queue and its reservations. Socket sessions send
messages to that loop and receive replies, so command I/O cannot hold the queue
while admission runs. Keep state changes in the owner and pass the clock into
admission so tests can exercise exact boundaries without sleeping.

The client owns the subprocess and terminal. Exercise lifecycle behavior through
the binary on an isolated socket, and test admission separately with a fake clock.
Keep direct operating-system calls in the FFI module. The native CI job covers
socket and process behavior, and the Miri job exercises the pure admission logic.

## Patterns

- macOS calls sit behind one narrow module so admission, brake and cliff logic are pure and testable with recorded counter values, as the Buck2 prototype replayed traces.
- Every threshold is a `config.toml` key with its default in the binary (`SPEC.md` section 12); no number is hard-coded at its use.
- Only queue jobs are ever signalled: the brake and the cliff act on the pgids clients declared, never on a process found by scanning.

## Verify Checklist
- [ ] The knowledge gate is green — at the START of the work as a baseline, and now.
      Every concept this work proved wrong is fixed (read-repair); `knowledge/` is never
      "out of scope" for the gate.
- [ ] Brake authorization and cliff victim selection protect the oldest running job. All
      group signals for the brake and cliff are restricted to queue jobs.
- [ ] No code path starts a command without a grant (daemon down means exit 125).
- [ ] A behaviour change that differs from `SPEC.md` updates `SPEC.md` in the same change.
- [ ] Exit codes and `maq:` lines match `SPEC.md` section 4.

## Related

- [architecture](/architecture/architecture.md) — when a convention depends on the system structure
