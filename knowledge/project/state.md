---
type: Reference
title: state
description: What is working, what is not yet built, and what is known to be broken — one line per item, a snapshot and not a history. The evidence behind each line is in state-evidence.
tags:
- state
- status
- known issues
- not yet built
sources: []
code_refs: []
last_updated: 2026-11-28
stale_after: 2027-02-28
---

# Current Project State

The bracket on each line says how far the claim reaches: [spec] decided and written in `SPEC.md`, [code] built and tested, [release] in a Homebrew release. The evidence is in [state-evidence](/project/state-evidence.md), under the same item in the same order.

**Working:**
- None yet: the repository holds the v1 spec, the guardrails and an empty `maq` binary. [spec]

**Not yet built:**
- `maq run` and the daemon: socket, grant, admission by memory request in the memory budget, exit codes, signals, `maq:` lines, `maq status`. [spec]
- Measurement tick, pressure gate, reservation that follows the footprint. [spec]
- Brake: freeze newest, resume oldest, damping. [spec]
- Cliff: thresholds, victim choice, requeue at the head, exit 137. [spec]
- Restart without a state file, orphans, protocol N and N−1, `maq service`, `config.toml`. [spec]
- Release through `dist` and the `alvistar/homebrew-tap` formula. [spec]

**Known issues:**
- None known.

## Related

- [state-evidence](/project/state-evidence.md) — the dates, figures and owed checks behind each line
- [architecture](/architecture/architecture.md) — the components these items belong to
