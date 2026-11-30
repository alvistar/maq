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
last_updated: 2026-11-30
stale_after: 2027-02-28
---

# Current Project State

The bracket on each line says how far the claim reaches: [spec] decided and written in `SPEC.md`, [code] built and tested, [release] in a Homebrew release. The evidence is in [state-evidence](/project/state-evidence.md), under the same item in the same order.

**Working:**
- The user daemon recovers connected jobs after restart, retains ownerless reservations, negotiates N and N−1, and loads startup config. Service install and uninstall are exercised with an isolated HOME. [code]
- `maq run` and `maq status` use a per-user daemon with Grant-based admission by declared memory request. [code]
- The measurement tick drives the pressure gate and updates reservations from the current footprint. [code]
- The brake freezes newest and resumes oldest with damping on connected jobs; its threshold comes from a profile (`balanced` by default). [code]
- The cliff selects a queue victim near the compressor or swap limit and retries the command at the head. [code]
- Under the LaunchAgent the daemon logs to `log_file` (default `~/Library/Logs/maq/daemon.log`, or `install --log`), timestamped, snapshot when calm, every tick while armed, capped in place; the policy is `log_*` keys; old logs go only on a yes or `--purge`. [code]
- A brake or cliff authorization expires after one tick; a paused `maq run` is dropped as a lost client, checked by the Quint model in `models/`. [code]
- maq is released by tag: the tag workflow publishes the Apple Silicon archive on GitHub and the formula in `alvistar/homebrew-tap`; the current version is `VERSION` and its notes are in `CHANGELOG.md`; user docs are in `README.md` and `docs/`. [release]

**Not yet built:**
- Tuning from real runs after v1: the cliff margin, the compressor ratio, the gate and resume values, and the profiles on other Macs. [spec]

**Known issues:**
- None known.

## Related

- [state-evidence](/project/state-evidence.md) — the dates, figures and owed checks behind each line
- [architecture](/architecture/architecture.md) — the components these items belong to
