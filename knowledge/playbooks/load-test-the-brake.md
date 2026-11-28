---
type: Playbook
title: "Load-test the brake and the cliff without harming the Mac"
description: "Drive nc/c down with incompressible memory hogs to watch maq freeze, resume and kill, as the Buck2 prototype did."
tags:
- brake
- cliff
- load
- test
- memory
sources: []
code_refs: []
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Load-test the brake and the cliff without harming the Mac

## Context
The brake must be seen acting on a real Mac; compressible test memory never reaches pressure. The method comes from [the Buck2 prototype](https://github.com/alvistar/guardrails/issues/14).

## Steps
1. Allocate incompressible memory (random bytes, e.g. `os.urandom`) in jobs started through `maq run`: one 6 GiB victim that keeps writing its pages, then three 4 GiB hogs.
2. On the 48 GiB Mac this pushed nc/c to 0.71 (level 2) on 2026-11-28.
3. Watch `maq status` and the `maq:` lines: newest frozen first, oldest never.
4. A frozen job's memory left RAM in about 16 s in the prototype.

[VERIFY AFTER FIRST IMPLEMENTATION]: the commands against a development daemon, and how close to the cliff a test may go.

## Gotchas
- Pressure from processes outside the queue looks the same to nc/c; close other heavy apps first.
- Do not drive the real cliff on a work machine: macOS stalls rather than killing at random.

## Verify
Start the hogs outside `maq run`: the brake must freeze nothing.

## Debug
Nothing freezes → only one queue job runs (the oldest is never frozen).

## Related
- [architecture](/architecture/architecture.md) — brake and cliff components
- [read-macos-memory-counters](/playbooks/read-macos-memory-counters.md) — what the numbers mean
